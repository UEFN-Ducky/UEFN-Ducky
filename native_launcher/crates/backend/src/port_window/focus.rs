//! Focus windows (`focus_windows.py`): each is one OS window holding a group of tabs. The
//! launcher draws them; this keeps the groups and tells it what to open, raise, close and
//! run in a page (`window_open` / `window_raise` / `window_close` / `window_js` events).

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Map, Value};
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
    opened: Instant,
}

static GROUPS: LazyLock<Mutex<Vec<Group>>> = LazyLock::new(Default::default);

fn groups() -> MutexGuard<'static, Vec<Group>> {
    GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(args: &Fields, key: &str) -> String {
    args.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
}

/// A page needs a moment after `window_open` before its hooks exist.
/// ponytail: a fixed wait plus the script polling for its hook (15 s); a page slower than
/// that to load loses the call. Upgrade: the launcher queues scripts until its page loads.
const NEW_PAGE_WAIT: Duration = Duration::from_millis(1500);

/// Scripts go out in order, each no earlier than its window's page can take it.
static JS: LazyLock<tokio::sync::mpsc::UnboundedSender<(Instant, String, String)>> = LazyLock::new(|| {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, String, String)>();
    tokio::spawn(async move {
        while let Some((at, wid, js)) = rx.recv().await {
            tokio::time::sleep_until(at).await;
            crate::launcher_event("window_js", json!({"wid": wid, "js": js}));
        }
    });
    tx
});

/// `window.<hook>(payload)` in window `wid` ("main": the main window), once the hook is there.
fn call_hook(wid: &str, hook: &str, payload: Value) {
    let ready = groups().iter().find(|g| g.wid == wid).map(|g| g.opened + NEW_PAGE_WAIT).unwrap_or_else(Instant::now);
    let js = format!("(function f(n){{if(window.{hook})window.{hook}({payload});else if(n>0)setTimeout(function(){{f(n-1)}},100)}})(150)");
    let _ = JS.send((ready, wid.to_string(), js));
}

fn tab_hook(wid: &str, hook: &str, focus_id: &str, title: &str) {
    call_hook(wid, hook, json!({"focus_id": focus_id, "title": title}));
}

fn raise(wid: &str) {
    crate::launcher_event("window_raise", json!({"wid": wid}));
}

fn close(wid: &str) {
    tabs::drop_window(wid);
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

/// A new window for `focus_id`, at its saved bounds (else 720x520), raised.
async fn create_group(api: &Api, focus_id: &str, title: &str) -> String {
    let wid = new_wid();
    tabs::claim(focus_id, &wid);
    let port = crate::api::project_files::panel_port(&crate::app_data_dir());
    let url = format!("http://127.0.0.1:{port}/?focus={}&title={}&wid={}", quote(focus_id), quote(title), quote(&wid));
    let shown = if title.trim().is_empty() { focus_id } else { title.trim() };
    let saved = match api.repos.store().await {
        Ok(store) => crate::store::kv::get_doc(store, "workspace_state", format!("bounds:focus:{focus_id}")).await.ok().flatten(),
        Err(_) => None,
    };
    let saved = saved.filter(|b| ["x", "y", "width", "height"].iter().all(|k| b[k].is_number()));
    let at = |k: &str| saved.as_ref().map_or(Value::Null, |b| json!(b[k].as_f64().unwrap_or_default() as i64));
    let size = |k: &str, d: i64| saved.as_ref().map_or(d, |b| b[k].as_f64().unwrap_or_default() as i64);
    groups().push(Group { wid: wid.clone(), tabs: vec![(focus_id.to_string(), title.to_string())], layout: None, opened: Instant::now() });
    crate::launcher_event(
        "window_open",
        json!({"wid": wid, "url": url, "title": format!("{shown} — UEFN Ducky"), "x": at("x"), "y": at("y"), "w": size("width", 720), "h": size("height", 520)}),
    );
    raise(&wid);
    wid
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
        None => drop(create_group(&api, &focus_id, &title).await),
    }
    Ok(Value::Null)
}

/// The launcher hit-tests the drop itself (onto a focus window: adopt; onto the main
/// window: false), so a call that reaches here tears off a new window.
pub async fn open_focus_window_at_point(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (focus_id, title) = (required(&args)?, args.get("title").map(pystr).unwrap_or_default());
    if !raise_existing(&focus_id, &title) {
        create_group(&api, &focus_id, &title).await;
    }
    Ok(true.into())
}

/// A tab was grabbed, or its menu opened: have a hidden window loaded for it.
pub async fn prepare_focus_window(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(Value::Null)
}

/// A focus window's page: `stage` "hooks" (it takes tabs now) or "shown" (its first tab is drawn).
pub async fn focus_window_ready(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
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
            None => target = Some(create_group(&api, &id, &title).await),
        }
    }
    if let Some(wid) = target {
        raise(&wid);
    }
    Ok(Value::Null)
}

/// A drop onto focus window `wid` (no hit test).
pub async fn adopt_tab_into_this_focus_window(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (focus_id, title, wid) = (required(&args)?, args.get("title").map(pystr).unwrap_or_default(), text(&args, "wid"));
    if !groups().iter().any(|g| g.wid == wid) {
        return Err("not a focus window".into());
    }
    add_tab(&wid, &focus_id, &title);
    Ok(Value::Null)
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
    let (wid, title, remaining) = {
        let mut all = groups();
        let Some(group) = all.iter_mut().find(|g| g.tabs.iter().any(|(id, _)| id == focus_id)) else { return };
        if !only_wid.is_empty() && group.wid != only_wid {
            return;
        }
        let at = group.tabs.iter().position(|(id, _)| id == focus_id).unwrap_or_default();
        let (_, title) = group.tabs.remove(at);
        let (wid, remaining) = (group.wid.clone(), group.tabs.len());
        if remaining == 0 {
            all.retain(|g| g.wid != wid);
        }
        (wid, title, remaining)
    };
    if remaining == 0 {
        log_close(api, &wid, if reason.is_empty() { "last tab closed" } else { reason }, &[focus_id.to_string()]).await;
        close(&wid);
    } else {
        tab_hook(&wid, "__uefnFocusTabClose", focus_id, &title);
    }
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
                None => wid = Some(create_group(&api, &id, &title).await),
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
}
