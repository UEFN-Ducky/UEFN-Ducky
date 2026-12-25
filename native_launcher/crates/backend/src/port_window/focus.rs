//! Focus windows (`focus_windows.py`): each is one OS window holding a group of tabs. The
//! launcher draws them; this keeps the groups and tells it what to open, raise, close and
//! run in a page (`window_open` / `window_raise` / `window_close` / `window_js` events).
//!
//! A window's page says when it takes tabs and when its first one is drawn
//! ([`focus_window_ready`]): scripts wait for the first word, the window comes on screen at the
//! second. One window with no tab may be loaded ahead, hidden ([`prepare_focus_window`]).

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::tabs;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

struct Group {
    wid: String,
    /// (tab id, title) in the order they joined; the first is the birth tab.
    tabs: Vec<(String, String)>,
    layout: Option<Value>,
}

static GROUPS: LazyLock<Mutex<Vec<Group>>> = LazyLock::new(Default::default);

fn groups() -> MutexGuard<'static, Vec<Group>> {
    GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(args: &Fields, key: &str) -> String {
    args.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
}

/// A page that never says it takes tabs gets its scripts after this long all the same.
const NO_WORD: Duration = Duration::from_secs(15);
/// A window whose page is there already comes on screen this long after the drop at the latest.
const SHOWN_BY: Duration = Duration::from_millis(400);
/// The same for a window whose page still has to load.
const FRESH_SHOWN_BY: Duration = Duration::from_secs(3);
/// The window loaded ahead goes when no tab was grabbed for this long.
const SPARE_KEPT: Duration = Duration::from_secs(5 * 60);
/// With less memory free (GB) no window is loaded ahead.
const SPARE_FREE_GB: f64 = 2.0;
/// What the window loaded ahead has for a tab: none (`utils/spareWindow.ts` knows it too).
const SPARE_ID: &str = "spare:window";

/// The page of a focus window, from `window_open` on.
struct Page {
    opened: Instant,
    /// Its tab hooks are there: scripts go out at once.
    takes_tabs: bool,
    /// Its scripts until then, in order.
    waiting: Vec<String>,
    /// Its window is on screen. Until then nothing raises it but [`show_when_drawn`].
    shown: bool,
    /// Its first tab is drawn.
    drawn: Arc<Notify>,
}

impl Page {
    fn new(shown: bool) -> Page {
        Page { opened: Instant::now(), takes_tabs: false, waiting: Vec::new(), shown, drawn: Arc::default() }
    }

    /// The script to send now; none: it waits for the page's word.
    fn script(&mut self, js: String) -> Option<String> {
        if self.takes_tabs {
            return Some(js);
        }
        self.waiting.push(js);
        None
    }

    /// From here on it takes tabs: what waited, in order, each once. A page that loaded again
    /// says so again and gets nothing twice.
    fn ready(&mut self) -> Vec<String> {
        self.takes_tabs = true;
        std::mem::take(&mut self.waiting)
    }
}

/// By window id. "main" is never in here: its scripts go out at once.
static PAGES: LazyLock<Mutex<HashMap<String, Page>>> = LazyLock::new(Default::default);

fn pages() -> MutexGuard<'static, HashMap<String, Page>> {
    PAGES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn send_js(wid: &str, js: String) {
    crate::launcher_event("window_js", json!({"wid": wid, "js": js}));
}

/// `window.<hook>(payload)` in window `wid` ("main": the main window), once the hook is there.
fn call_hook(wid: &str, hook: &str, payload: Value) {
    let js = format!("(function f(n){{if(window.{hook})window.{hook}({payload});else if(n>0)setTimeout(function(){{f(n-1)}},100)}})(150)");
    // Sent under the lock: nothing overtakes what waited.
    let mut all = pages();
    let now = match all.get_mut(wid) {
        Some(page) => page.script(js),
        None => Some(js),
    };
    if let Some(js) = now {
        send_js(wid, js);
    }
}

fn page_takes_tabs(wid: &str) {
    let mut all = pages();
    if let Some(page) = all.get_mut(wid) {
        for js in page.ready() {
            send_js(wid, js);
        }
    }
}

/// Keep `wid`'s page from its `window_open` on. No word from it: see [`NO_WORD`].
fn open_page(wid: &str, shown: bool) {
    pages().insert(wid.to_string(), Page::new(shown));
    let wid = wid.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(NO_WORD).await;
        if pages().get(&wid).is_none_or(|page| page.takes_tabs) {
            return;
        }
        if !drop_spare(Some(&wid)) {
            page_takes_tabs(&wid);
        }
    });
}

/// `wid` on screen once its first tab is drawn, after `limit` at the latest.
async fn show_when_drawn(wid: String, limit: Duration) {
    let waits = pages().get(&wid).filter(|page| !page.shown).map(|page| page.drawn.clone());
    if let Some(drawn) = waits {
        let _ = tokio::time::timeout(limit, drawn.notified()).await;
    }
    let there = pages().get_mut(&wid).map(|page| page.shown = true).is_some();
    // Closed again while it was drawn: nothing to show.
    if there {
        raise(&wid);
    }
}

/// The window loaded ahead, hidden, with no tab: in no group until a tab takes it.
struct Spare {
    wid: String,
    /// The last time a tab was grabbed.
    used: Instant,
}

static SPARE: Mutex<Option<Spare>> = Mutex::new(None);

fn the_spare() -> MutexGuard<'static, Option<Spare>> {
    SPARE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A tab was grabbed: the id of the window to load for it; none when one is there (it is kept
/// longer then) or memory is short.
fn wants_spare(spare: &mut Option<Spare>, now: Instant, free_gb: f64) -> Option<String> {
    if let Some(spare) = spare {
        spare.used = now;
        return None;
    }
    if free_gb < SPARE_FREE_GB {
        return None;
    }
    let wid = new_wid();
    *spare = Some(Spare { wid: wid.clone(), used: now });
    Some(wid)
}

/// How long the taken window may stay unseen; none: its page should have been there long ago,
/// a new window is quicker. `age`: since it was opened.
fn spare_shown_by(age: Duration, takes_tabs: bool) -> Option<Duration> {
    if takes_tabs {
        return Some(SHOWN_BY);
    }
    (age < FRESH_SHOWN_BY + SHOWN_BY).then(|| FRESH_SHOWN_BY.saturating_sub(age).max(SHOWN_BY))
}

/// The window loaded ahead, for one tab only, and how long it may stay unseen.
fn take_spare() -> Option<(String, Duration)> {
    let wid = the_spare().take()?.wid;
    let limit = pages().get(&wid).and_then(|page| spare_shown_by(page.opened.elapsed(), page.takes_tabs));
    if limit.is_none() {
        close(&wid);
    }
    limit.map(|limit| (wid, limit))
}

/// Close the window loaded ahead (`only`: when it is that one). False: there was none.
fn drop_spare(only: Option<&str>) -> bool {
    let gone = the_spare().take_if(|spare| only.is_none_or(|wid| wid == spare.wid));
    if let Some(spare) = &gone {
        close(&spare.wid);
    }
    gone.is_some()
}

/// Closes it once nobody grabbed a tab for [`SPARE_KEPT`].
async fn expire_spare(wid: String) {
    loop {
        let until = the_spare().as_ref().filter(|spare| spare.wid == wid).map(|spare| spare.used + SPARE_KEPT);
        match until {
            None => return,
            Some(until) if until <= Instant::now() => break,
            Some(until) => tokio::time::sleep_until(until).await,
        }
    }
    drop_spare(Some(&wid));
}

fn tab_hook(wid: &str, hook: &str, focus_id: &str, title: &str) {
    call_hook(wid, hook, json!({"focus_id": focus_id, "title": title}));
}

fn raise(wid: &str) {
    if pages().get(wid).is_some_and(|page| !page.shown) {
        return; // it comes to the front when it is shown
    }
    crate::launcher_event("window_raise", json!({"wid": wid}));
}

fn close(wid: &str) {
    tabs::drop_window(wid);
    pages().remove(wid);
    crate::launcher_event("window_close", json!({"wid": wid}));
}

async fn log_close(api: &Api, wid: &str, reason: &str, tab_ids: &[String]) {
    let tabs = if tab_ids.is_empty() { "-".to_string() } else { tab_ids.join(",") };
    crate::api::reports::record_activity(api, "focus-window", &format!("closed {wid} ({reason}) tabs={tabs}")).await;
}

/// Hand a closing window's tabs back to the main window; terminals close with it.
fn return_tabs(tabs: &[(String, String)]) {
    for (id, title) in tabs.iter().filter(|(id, _)| !id.starts_with("terminal:")) {
        tab_hook("main", "__uefnFocusTabReturn", id, title);
    }
}

/// `urllib.parse.quote(text, safe='')`.
fn quote(text: &str) -> String {
    let keep = |byte: u8| byte.is_ascii_alphanumeric() || b"_.-~".contains(&byte);
    text.bytes().map(|byte| if keep(byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect()
}

fn new_wid() -> String {
    let n = RandomState::new().hash_one(std::time::SystemTime::now());
    format!("focus-{:012x}", n & 0xffff_ffff_ffff)
}

fn page_url(focus_id: &str, title: &str, wid: &str) -> String {
    let port = crate::api::project_files::panel_port(&crate::app_data_dir());
    format!("http://127.0.0.1:{port}/?focus={}&title={}&wid={}", quote(focus_id), quote(title), quote(wid))
}

/// A window for `focus_id`, the one loaded ahead when there is one: its corner at `corner`,
/// else where it was last, at its saved size (else 720x520). The second half ends when the
/// window is on screen, with its tab in it.
async fn create_group(api: &Api, focus_id: &str, title: &str, corner: Option<(i64, i64)>) -> (String, JoinHandle<()>) {
    let shown = if title.trim().is_empty() { focus_id } else { title.trim() };
    let saved = match api.repos.store().await {
        Ok(store) => crate::store::kv::get_doc(store, "workspace_state", format!("bounds:focus:{focus_id}")).await.ok().flatten(),
        Err(_) => None,
    };
    let saved = saved.filter(|b| ["x", "y", "width", "height"].iter().all(|k| b[k].is_number()));
    let at = |k: &str| saved.as_ref().map_or(Value::Null, |b| json!(b[k].as_f64().unwrap_or_default() as i64));
    let (x, y) = corner.map_or_else(|| (at("x"), at("y")), |(x, y)| (json!(x), json!(y)));
    let size = |k: &str, d: i64| saved.as_ref().map_or(d, |b| b[k].as_f64().unwrap_or_default() as i64);
    // Only the Windows launcher keeps a window unseen until `window_raise`.
    let unseen = cfg!(windows);
    let taken = take_spare();
    let loaded = taken.is_some();
    let (wid, limit) = taken.unwrap_or_else(|| (new_wid(), FRESH_SHOWN_BY));
    tabs::claim(focus_id, &wid);
    groups().push(Group { wid: wid.clone(), tabs: vec![(focus_id.to_string(), title.to_string())], layout: None });
    if !loaded {
        open_page(&wid, !unseen);
    }
    let url = page_url(focus_id, title, &wid);
    crate::launcher_event(
        "window_open",
        json!({"wid": wid, "url": url, "title": format!("{shown} — UEFN Ducky"), "x": x, "y": y, "w": size("width", 720), "h": size("height", 520), "hidden": false, "unseen": unseen}),
    );
    // A page loaded ahead has no tab in its address.
    if loaded {
        tab_hook(&wid, "__uefnFocusTabOpen", focus_id, title);
    }
    let on_screen = tokio::spawn(show_when_drawn(wid.clone(), limit));
    (wid, on_screen)
}

/// `_add_tab_to_group`: a tab it has is activated, a new one opens in it.
fn add_tab(wid: &str, focus_id: &str, title: &str) {
    let fresh = {
        let mut all = groups();
        let Some(group) = all.iter_mut().find(|g| g.wid == wid) else { return };
        let fresh = !group.tabs.iter().any(|(id, _)| id == focus_id);
        if fresh {
            group.tabs.push((focus_id.to_string(), title.to_string()));
        }
        fresh
    };
    if fresh {
        tabs::claim(focus_id, wid);
        tab_hook(wid, "__uefnFocusTabOpen", focus_id, title);
    } else {
        tab_hook(wid, "__uefnFocusTabActivate", focus_id, title);
    }
    raise(wid);
}

fn group_of(focus_id: &str) -> Option<String> {
    groups().iter().find(|g| g.tabs.iter().any(|(id, _)| id == focus_id)).map(|g| g.wid.clone())
}

/// Take `focus_id` out of group `wid`: its title and how many tabs stay. The group goes with
/// its last tab.
fn take_out(all: &mut Vec<Group>, wid: &str, focus_id: &str) -> Option<(String, usize)> {
    let group = all.iter_mut().find(|g| g.wid == wid)?;
    let at = group.tabs.iter().position(|(id, _)| id == focus_id)?;
    let (_, title) = group.tabs.remove(at);
    let remaining = group.tabs.len();
    if remaining == 0 {
        all.retain(|g| g.wid != wid);
    }
    Some((title, remaining))
}

/// Window `wid` after [`take_out`]: it closes when `remaining` is 0, else its page drops the tab.
async fn tab_left(api: &Api, wid: &str, focus_id: &str, title: &str, remaining: usize, reason: &str) {
    if remaining == 0 {
        log_close(api, wid, reason, &[focus_id.to_string()]).await;
        close(wid);
    } else {
        tab_hook(wid, "__uefnFocusTabClose", focus_id, title);
    }
}

/// The tab's window to the front with the tab active; false when no window has it.
fn raise_existing(focus_id: &str, title: &str) -> bool {
    let Some(wid) = group_of(focus_id) else { return false };
    raise(&wid);
    tab_hook(&wid, "__uefnFocusTabActivate", focus_id, title);
    true
}

fn required(args: &Fields) -> Result<String, String> {
    Some(text(args, "focus_id")).filter(|id| !id.is_empty()).ok_or_else(|| "focus_id is required".to_string())
}

/// `solo` starts a new window; otherwise the tab joins the first one.
pub async fn open_focus_window(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (focus_id, title) = (required(&args)?, args.get("title").map(pystr).unwrap_or_default());
    if raise_existing(&focus_id, &title) {
        return Ok(Value::Null);
    }
    let primary = groups().first().map(|g| g.wid.clone());
    match primary.filter(|_| !args.get("solo").is_some_and(truthy)) {
        Some(wid) => add_tab(&wid, &focus_id, &title),
        // The page that asked drops its tab at the answer: not before the new window shows it.
        None => {
            let (_, on_screen) = create_group(&api, &focus_id, &title, None).await;
            let _ = on_screen.await;
        }
    }
    Ok(Value::Null)
}

/// The new window's corner; none for (0, 0), which a page sends when the drag left it.
fn drop_corner(args: &Fields) -> Option<(i64, i64)> {
    let at = |key: &str| args.get(key).and_then(Value::as_f64).unwrap_or_default() as i64;
    Some((at("screen_x"), at("screen_y"))).filter(|at| *at != (0, 0))
}

/// The launcher hit-tests the drop itself (onto a focus window: adopt; onto the main
/// window: back to it), so a call that reaches here tears off a new window, out of focus
/// window `wid` when the tab was in that one. The answer comes when the window is on screen,
/// and only then does the old one lose the tab.
pub async fn open_focus_window_at_point(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (focus_id, title, from) = (required(&args)?, args.get("title").map(pystr).unwrap_or_default(), text(&args, "wid"));
    let left = take_out(&mut groups(), &from, &focus_id);
    if left.is_none() && raise_existing(&focus_id, &title) {
        return Ok(true.into());
    }
    let (_, on_screen) = create_group(&api, &focus_id, &title, drop_corner(&args)).await;
    let _ = on_screen.await;
    if let Some((old_title, remaining)) = left {
        tab_left(&api, &from, &focus_id, &old_title, remaining, "last tab torn off").await;
    }
    Ok(true.into())
}

/// A tab was grabbed, or its menu opened: have a hidden window loaded for it. Only the Windows
/// launcher can keep one hidden.
pub async fn prepare_focus_window(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    if !cfg!(windows) {
        return Ok(Value::Null);
    }
    let free_gb = crate::app_services::low_memory::ram_gb().map_or(f64::INFINITY, |(free, _)| free);
    let wanted = wants_spare(&mut the_spare(), Instant::now(), free_gb);
    if let Some(wid) = wanted {
        open_page(&wid, false);
        let url = page_url(SPARE_ID, "", &wid);
        crate::launcher_event("window_open", json!({"wid": wid, "url": url, "title": "UEFN Ducky", "w": 720, "h": 520, "hidden": true}));
        tokio::spawn(expire_spare(wid));
    }
    Ok(Value::Null)
}

/// A focus window's page: `stage` "hooks" (it takes tabs now) or "shown" (its first tab is drawn).
pub async fn focus_window_ready(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wid = text(&args, "wid");
    match text(&args, "stage").as_str() {
        "hooks" => page_takes_tabs(&wid),
        "shown" => {
            if let Some(page) = pages().get(&wid) {
                page.drawn.notify_one();
            }
        }
        _ => {}
    }
    Ok(Value::Null)
}

/// Move a batch of tabs into ONE window (sidebar-only hand-off); tabs already in a window stay.
pub async fn open_focus_window_group(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wanted: Vec<(String, String)> = args
        .get("tabs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let id = t.get("focus_id").filter(|v| truthy(v)).map(pystr)?.trim().to_string();
            (!id.is_empty()).then(|| (id, t.get("title").filter(|v| truthy(v)).map(pystr).unwrap_or_default()))
        })
        .collect();
    let mut target: Option<String> = None;
    for (id, title) in wanted {
        if let Some(wid) = group_of(&id) {
            target.get_or_insert(wid);
            continue;
        }
        match &target {
            Some(wid) => add_tab(wid, &id, &title),
            None => target = Some(create_group(&api, &id, &title, None).await.0),
        }
    }
    if let Some(wid) = target {
        raise(&wid);
    }
    Ok(Value::Null)
}

/// A drop onto focus window `wid` (no hit test). True: the tab is there now, and no longer in
/// the focus window it came from.
pub async fn adopt_tab_into_this_focus_window(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (focus_id, title, wid) = (required(&args)?, args.get("title").map(pystr).unwrap_or_default(), text(&args, "wid"));
    if !groups().iter().any(|g| g.wid == wid) {
        return Err("not a focus window".into());
    }
    let from = group_of(&focus_id).filter(|from| *from != wid);
    let left = from.and_then(|from| take_out(&mut groups(), &from, &focus_id).map(|left| (from, left)));
    add_tab(&wid, &focus_id, &title);
    if let Some((from, (old_title, remaining))) = left {
        tab_left(&api, &from, &focus_id, &old_title, remaining, "last tab joined another window").await;
    }
    Ok(true.into())
}

pub async fn raise_focus_window(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let focus_id = text(&args, "focus_id");
    if !focus_id.is_empty() {
        let title = groups().iter().flat_map(|g| &g.tabs).find(|(id, _)| *id == focus_id).map(|(_, t)| t.clone()).unwrap_or_default();
        raise_existing(&focus_id, &title);
    }
    Ok(Value::Null)
}

/// Tab ids any focus window holds.
pub async fn list_focus_tab_ids(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(groups().iter().flat_map(|g| g.tabs.iter().map(|(id, _)| id.clone())).collect::<Vec<_>>().into())
}

/// Tell the main window which tab a focus window shows (sidebar sync).
pub async fn notify_focus_tab_active(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let focus_id = text(&args, "focus_id");
    if !focus_id.is_empty() {
        tab_hook("main", "__uefnFocusTabActive", &focus_id, &args.get("title").map(pystr).unwrap_or_default());
    }
    Ok(Value::Null)
}

/// Keep a window's split layout (saved with the editor workspace).
pub async fn report_focus_window_layout(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let birth = args.get("birth_tab_id").map(pystr).unwrap_or_default();
    let mut all = groups();
    if let Some(group) = all.iter_mut().find(|g| !g.tabs.is_empty() && g.tabs.iter().any(|(id, _)| *id == birth)) {
        group.layout = args.get("layout").filter(|l| l.is_object()).cloned();
    }
    Ok(Value::Null)
}

/// Close a tab in its focus window; the last one closes the window.
async fn close_tab(api: &Api, focus_id: &str, reason: &str, only_wid: &str) {
    let Some(wid) = group_of(focus_id).filter(|wid| only_wid.is_empty() || wid == only_wid) else { return };
    let Some((title, remaining)) = take_out(&mut groups(), &wid, focus_id) else { return };
    tab_left(api, &wid, focus_id, &title, remaining, if reason.is_empty() { "last tab closed" } else { reason }).await;
}

pub async fn close_focus_window(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let focus_id = text(&args, "focus_id");
    if !focus_id.is_empty() {
        close_tab(&api, &focus_id, &text(&args, "reason"), &text(&args, "wid")).await;
    }
    Ok(Value::Null)
}

/// Reopen a file/chat tab in the main window; false for a terminal or a tab no (such) window has.
pub async fn return_tab_to_main(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (focus_id, only_wid) = (text(&args, "focus_id"), text(&args, "wid"));
    if focus_id.is_empty() || focus_id.starts_with("terminal:") {
        return Ok(false.into());
    }
    let Some(wid) = group_of(&focus_id).filter(|wid| only_wid.is_empty() || *wid == only_wid) else {
        return Ok(false.into());
    };
    tab_hook("main", "__uefnFocusTabReturn", &focus_id, &args.get("title").map(pystr).unwrap_or_default());
    close_tab(&api, &focus_id, "last tab returned to main", &wid).await;
    Ok(true.into())
}

pub async fn close_all_focus_windows(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    drop_spare(None);
    let all: Vec<Group> = std::mem::take(&mut *groups());
    for group in all {
        close(&group.wid);
    }
    Ok(Value::Null)
}

/// `close_this_window`: focus window `wid` closes. `return_tabs` (its own close button, an
/// OS close) hands its tabs back to the main window; closes after a tab went away don't.
pub async fn close_this_window(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wid = text(&args, "wid");
    let Some(at) = groups().iter().position(|g| g.wid == wid) else { return Ok(Value::Null) };
    let group = groups().remove(at);
    let ids: Vec<String> = group.tabs.iter().map(|(id, _)| id.clone()).collect();
    let reason = text(&args, "reason");
    log_close(&api, &wid, if reason.is_empty() { "close_this_window" } else { &reason }, &ids).await;
    if args.get("return_tabs").is_some_and(truthy) {
        return_tabs(&group.tabs);
    }
    close(&wid);
    Ok(Value::Null)
}

/// Reopen focus windows from a saved snapshot (app restart).
pub async fn restore_focus_windows(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    for raw in args.get("groups").and_then(Value::as_array).into_iter().flatten() {
        let ids: Vec<String> = raw["tabIds"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(String::from).collect();
        let Some(first) = ids.first() else { continue };
        let birth = raw["birthTabId"].as_str().map(str::trim).filter(|b| ids.iter().any(|t| t == b)).unwrap_or(first).to_string();
        let ordered = std::iter::once(birth.clone()).chain(ids.iter().filter(|t| **t != birth).cloned());
        let mut wid: Option<String> = None;
        for id in ordered {
            let title = raw["titles"].get(&id).filter(|t| truthy(t)).map(pystr).unwrap_or_else(|| id.split_once(':').map_or(id.as_str(), |(_, rest)| rest).to_string());
            match &wid {
                Some(w) => add_tab(w, &id, &title),
                None => wid = Some(create_group(&api, &id, &title, None).await.0),
            }
        }
        if let (Some(wid), Some(layout)) = (wid, raw.get("layout").filter(|l| l.is_object())) {
            if let Some(group) = groups().iter_mut().find(|g| g.wid == wid) {
                group.layout = Some(layout.clone());
            }
            call_hook(&wid, "__uefnFocusRestoreLayout", json!({"layout": layout}));
        }
    }
    Ok(Value::Null)
}

/// `focus_windows.export_snapshot`: the live groups for the editor workspace.
pub fn export_snapshot() -> Vec<Value> {
    groups()
        .iter()
        .filter(|g| !g.tabs.is_empty())
        .map(|g| {
            let mut out = json!({
                "birthTabId": g.tabs[0].0,
                "tabIds": g.tabs.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                "titles": g.tabs.iter().map(|(id, t)| (id.clone(), Value::from(t.clone()))).collect::<Map<_, _>>(),
            });
            if let Some(layout) = &g.layout {
                out["layout"] = layout.clone();
            }
            out
        })
        .collect()
}

/// ponytail: the page asks from its own window, and behind the launcher every page answers
/// false here as Python's did (the launcher's caller is its main window).
pub async fn is_focus_window(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(false.into())
}

/// ponytail: a no-op behind the launcher, as Python's (it moved pywebview windows only).
pub async fn dock_focus_window_beside_main(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_quote_like_python_and_wids_fit_the_window_mark() {
        assert_eq!(quote("file:a b/é"), "file%3Aa%20b%2F%C3%A9");
        let wid = new_wid();
        assert!(wid.len() == 18 && i64::from_str_radix(&wid[6..], 16).is_ok());
    }

    fn group(wid: &str, tabs: &[&str]) -> Group {
        Group { wid: wid.into(), tabs: tabs.iter().map(|t| (t.to_string(), format!("T {t}"))).collect(), layout: None }
    }

    #[test]
    fn a_tab_torn_out_of_two_leaves_one_and_the_last_takes_the_group_along() {
        let mut all = vec![group("focus-a", &["chat:1", "plugin:browser/main"]), group("focus-b", &["chat:2"])];
        assert_eq!(take_out(&mut all, "focus-a", "plugin:browser/main"), Some(("T plugin:browser/main".into(), 1)));
        assert_eq!(all[0].tabs, [("chat:1".to_string(), "T chat:1".to_string())]);
        assert_eq!(take_out(&mut all, "focus-a", "chat:2"), None, "another window's tab stays there");
        assert_eq!(take_out(&mut all, "main", "chat:1"), None, "the main window has no group");
        assert_eq!(take_out(&mut all, "focus-a", "chat:1"), Some(("T chat:1".into(), 0)));
        assert_eq!(all.iter().map(|g| g.wid.as_str()).collect::<Vec<_>>(), ["focus-b"]);
    }

    #[test]
    fn a_new_window_opens_at_the_drop_point_when_there_is_one() {
        let at = |x: Value, y: Value| drop_corner(json!({"screen_x": x, "screen_y": y}).as_object().unwrap());
        assert_eq!(at(json!(-900), json!(40.6)), Some((-900, 40)));
        assert_eq!(at(json!(0), json!(0)), None);
        assert_eq!(at(Value::Null, Value::Null), None);
    }

    #[test]
    fn scripts_wait_for_the_pages_word_and_go_out_in_order_once() {
        let mut page = Page::new(false);
        for js in ["open", "activate", "layout"] {
            assert_eq!(page.script(js.into()), None);
        }
        assert_eq!(page.ready(), ["open", "activate", "layout"]);
        assert_eq!(page.script("close".into()), Some("close".into()), "after the word: at once");
        // It loaded again (a crash, an update) and says so again.
        assert!(page.ready().is_empty(), "what was sent stays sent");
    }

    #[tokio::test]
    async fn the_word_frees_only_its_own_window_and_main_never_waits() {
        let (one, two) = (new_wid(), new_wid());
        open_page(&one, false);
        open_page(&two, false);
        for wid in [one.as_str(), two.as_str(), "main"] {
            tab_hook(wid, "__uefnFocusTabOpen", "chat:1", "A");
        }
        let waits = |wid: &str| pages().get(wid).map(|page| page.waiting.len());
        assert_eq!((waits(&one), waits(&two), waits("main")), (Some(1), Some(1), None));
        page_takes_tabs(&one);
        assert_eq!((waits(&one), waits(&two)), (Some(0), Some(1)));
        close(&one);
        close(&two);
        assert_eq!((waits(&one), waits(&two)), (None, None));
    }

    #[tokio::test]
    async fn a_window_shows_when_its_tab_is_drawn_or_at_the_limit() {
        let long = Duration::from_secs(60);
        let on_screen = |wid: &str| pages().get(wid).map(|page| page.shown);
        // The word came before anybody waited for it, and it counts.
        let drawn = new_wid();
        open_page(&drawn, false);
        pages()[&drawn].drawn.notify_one();
        assert_eq!(on_screen(&drawn), Some(false));
        tokio::time::timeout(Duration::from_secs(10), show_when_drawn(drawn.clone(), long)).await.expect("the word shows it");
        assert_eq!(on_screen(&drawn), Some(true));
        // No word.
        let silent = new_wid();
        open_page(&silent, false);
        show_when_drawn(silent.clone(), Duration::from_millis(20)).await;
        assert_eq!(on_screen(&silent), Some(true));
        // A launcher that shows its windows at once has nothing to wait for.
        let at_once = new_wid();
        open_page(&at_once, true);
        tokio::time::timeout(Duration::from_secs(10), show_when_drawn(at_once.clone(), long)).await.expect("no wait");
        for wid in [drawn, silent, at_once] {
            close(&wid);
        }
        // Closed while it was drawn.
        show_when_drawn(new_wid(), long).await;
    }

    #[test]
    fn two_drags_load_one_window_and_it_is_taken_once() {
        let now = Instant::now();
        let mut spare = None;
        assert_eq!(wants_spare(&mut spare, now, 1.9), None, "memory is short");
        assert!(spare.is_none());
        let wid = wants_spare(&mut spare, now, 2.0).expect("one is loaded");
        let later = now + Duration::from_secs(200);
        assert_eq!(wants_spare(&mut spare, later, 16.0), None, "it is there already");
        let taken = spare.take().unwrap();
        assert!(taken.wid == wid && taken.used == later, "the second drag keeps it longer");
        assert_ne!(wants_spare(&mut spare, later, 16.0).expect("the next drag loads another"), wid);
    }

    #[test]
    fn a_loaded_window_shows_within_400_ms_and_a_dead_one_is_not_waited_for() {
        let ms = Duration::from_millis;
        assert_eq!(spare_shown_by(ms(60_000), true), Some(ms(400)));
        // Still loading: no longer than a new window would get.
        assert_eq!(spare_shown_by(ms(1000), false), Some(ms(2000)));
        assert_eq!(spare_shown_by(ms(2900), false), Some(ms(400)));
        assert_eq!(spare_shown_by(ms(3400), false), None);
    }

    #[tokio::test]
    async fn a_window_nobody_took_for_five_minutes_closes() {
        let Some(long_ago) = Instant::now().checked_sub(SPARE_KEPT) else { return };
        let (old, new) = (new_wid(), new_wid());
        open_page(&old, false);
        *the_spare() = Some(Spare { wid: old.clone(), used: long_ago });
        expire_spare(new.clone()).await; // that one was taken: not this task's business
        assert!(the_spare().is_some());
        assert!(!drop_spare(Some(&new)));
        expire_spare(old.clone()).await;
        assert!(the_spare().is_none() && !pages().contains_key(&old));
        assert!(!groups().iter().any(|g| g.wid == old), "it never was a group: no snapshot has it");
    }
}
