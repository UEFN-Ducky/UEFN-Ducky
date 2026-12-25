//! An extension's own pages in the Browser: its window under the toolbar's button (the pane
//! `<window>::xpopup`), and its options or another page of its own in a page tab. Such a pane shows
//! this one extension and nothing else, no agent reads it, and what it links to opens as a page tab.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::RefCell;
use std::collections::HashMap;

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, ExecuteScriptCompletedHandler, FocusChangedEventHandler, NavigationCompletedEventHandler,
};
use windows::core::HSTRING;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::WindowsAndMessaging::{IsChild, KillTimer, SetTimer};

use super::with;

/// How the plugin names an extension's page: `ducky-extension:<id>/popup`, `<id>/options` or
/// `<id>/page/<path in the extension>`.
pub(super) const SCHEME: &str = "ducky-extension:";
const OWN: &str = "chrome-extension://";

const NO_PAGE: &str = "This isn't a page of an extension.";
const OFF: &str = "This extension is off in this profile.";
const NO_WINDOW: &str = "This extension has no window of its own.";
const NO_OPTIONS: &str = "This extension has no options.";

/// A page of an extension.
#[derive(Debug, PartialEq)]
pub(super) struct Page {
    pub(super) extension: String,
    /// `chrome-extension://<id>/…`
    pub(super) url: String,
}

/// The pane is an extension's window, which lies over the page it belongs to.
pub(super) fn is_popup(pane_id: &str) -> bool {
    pane_id.ends_with("::xpopup")
}

/// The page `address` ([`SCHEME`]) means, when the extension is on in `profile`. Err: a sentence for
/// the person.
pub(super) fn address(address: &str, profile: &str) -> Result<Page, String> {
    page_of(address, |id| super::extensions::manifest_of(profile, id))
}

/// `manifest_of`: the manifest of an extension that is on, by its id.
fn page_of(address: &str, manifest_of: impl FnOnce(&str) -> Option<Value>) -> Result<Page, String> {
    let (id, what) = address.strip_prefix(SCHEME).and_then(|rest| rest.split_once('/')).filter(|(id, _)| super::crx::is_id(id)).ok_or(NO_PAGE)?;
    let manifest = manifest_of(id).ok_or(OFF)?;
    let named = |page: &Value| page.as_str().filter(|page| !page.is_empty()).map(String::from);
    let path = match what {
        "popup" => named(&manifest["action"]["default_popup"]).ok_or(NO_WINDOW)?,
        "options" => named(&manifest["options_ui"]["page"]).or_else(|| named(&manifest["options_page"])).ok_or(NO_OPTIONS)?,
        _ => what.strip_prefix("page/").ok_or(NO_PAGE)?.to_string(),
    };
    let path = inside(&path).ok_or(NO_PAGE)?;
    Ok(Page { extension: id.to_string(), url: format!("{OWN}{id}/{path}") })
}

/// `path` without the slash it may start with, when it stays in the extension. Its query and hash
/// are kept.
fn inside(path: &str) -> Option<&str> {
    let path = path.strip_prefix("./").or_else(|| path.strip_prefix('/')).unwrap_or(path);
    let file = path.split(['?', '#']).next()?;
    // The browser reads "%2e" as a dot and leaves tabs and line breaks out.
    let dots = file.to_ascii_lowercase().replace("%2e", ".");
    let stays = !file.is_empty() && !file.starts_with('/') && !file.contains(['\\', ':']) && !dots.split('/').any(|part| part == "..");
    (stays && !path.contains(char::is_control)).then_some(path)
}

/// The path of `url` in `extension`. None: it isn't one of its pages.
fn path_of<'a>(extension: &str, url: &'a str) -> Option<&'a str> {
    if !super::crx::is_id(extension) {
        return None;
    }
    url.strip_prefix(OWN)?.strip_prefix(extension)?.strip_prefix('/')
}

/// A pane of `extension` may show `url`: only the extension's own pages.
pub(super) fn may_go(extension: &str, url: &str) -> bool {
    url == "about:blank" || path_of(extension, url).is_some()
}

/// `url`, a page of `extension`, as the plugin names it ([`SCHEME`]). None: it isn't one of its pages.
pub(super) fn as_address(extension: &str, url: &str) -> Option<String> {
    let path = path_of(extension, url).filter(|path| inside(path) == Some(*path))?;
    Some(format!("{SCHEME}{extension}/page/{path}"))
}

// --- Its window --------------------------------------------------------------------------------

/// When its content is measured, after it loaded: many draw theirs a moment later.
const MEASURE_AT_MS: [u32; 3] = [150, 500, 1500];
/// How small and how big an extension's window may be, as in Chrome.
const SMALLEST: f64 = 25.0;
const LARGEST: [f64; 2] = [800.0, 600.0];

/// The size the page in an extension's window is laid out at while nobody knows how big it wants to
/// be: the largest, as in Chrome, for some choose their size by the room they find. None: the pane's.
pub(super) fn first_layout(pane_id: &str) -> Option<[f64; 2]> {
    with(|p| p.get(pane_id).filter(|x| is_popup(&x.id) && x.size == [0.0; 2]).map(|_| LARGEST))
}

/// What an extension's page finds here instead of Chrome's tabs. `chrome.tabs.create` would open a
/// window of the browser's own, and so would its options page. And to the browser the extension's
/// window is a tab as every pane, the one in front: asked for the person's tab, it would name itself,
/// and some take "I am in a tab" for a page that fills one. More rights than the person said yes to are never given: WebView2 has no box for that question and
/// would leave it open.
const TABS: &str = r#"(() => {
  if (location.protocol !== 'chrome-extension:' || !window.chrome || !chrome.tabs) return;
  const tabs = chrome.tabs, popup = "%POPUP%", site = "%SITE%";
  const answer = (promise, done) => {
    if (typeof done !== 'function') return promise;
    promise.then(done, () => done());
  };
  tabs.create = (what, done) => {
    const url = what && what.url ? new URL(what.url, location.origin + '/').href : 'about:blank';
    window.open(url);
    return answer(Promise.resolve({id: -1, index: 0, windowId: -1, active: true, url}), done);
  };
  const manifest = chrome.runtime.getManifest();
  const options = (manifest.options_ui && manifest.options_ui.page) || manifest.options_page;
  if (options) chrome.runtime.openOptionsPage = done => {
    window.open(chrome.runtime.getURL(options));
    return answer(Promise.resolve(), done);
  };
  const rights = chrome.permissions;
  if (rights) rights.request = (asked, done) => answer(rights.contains(asked), done);
  if (!popup) return;
  tabs.getCurrent = done => answer(Promise.resolve(), done);
  const query = tabs.query.bind(tabs);
  tabs.query = (asked, done) => {
    const a = asked || {};
    const here = a.active && (a.currentWindow || a.lastFocusedWindow || a.windowId !== undefined);
    if (!here) return answer(query(a), done);
    return answer(query({active: true}).then(all => all.filter(tab => tab.url === site).slice(0, 1)), done);
  };
})();"#;

/// True on an extension's page that has no [`TABS`].
const WITHOUT_TABS: &str = "location.protocol === 'chrome-extension:' && !!(window.chrome && chrome.tabs) && /native code/.test(chrome.tabs.create)";

/// The page that starts an extension's process never gets a script for new documents ([`TABS`]) from
/// WebView2; every later one does. So it loads once more.
fn load_again_without_tabs(page: &ICoreWebView2) {
    let again = page.clone();
    let done = ExecuteScriptCompletedHandler::create(Box::new(move |res: windows::core::Result<()>, answer: String| {
        if res.is_ok() && answer == "true" {
            unsafe { again.Reload() }?;
        }
        Ok(())
    }));
    let _ = unsafe { page.ExecuteScript(&HSTRING::from(WITHOUT_TABS), &done) };
}

/// `site`: the address the person is on.
fn tabs_script(popup: bool, site: &str) -> String {
    // The site last: nothing in it is looked at again.
    TABS.replace("\"%POPUP%\"", &popup.to_string()).replace("\"%SITE%\"", &json!(site).to_string())
}

/// How big the content would like to be, `[width, height]`, or null when it isn't there yet. By
/// Chrome's rule: as narrow as it can be, and as high as it then is.
const MEASURE: &str = r#"(() => {
  const root = document.documentElement;
  if (location.protocol !== 'chrome-extension:' || !root || !document.body) return null;
  const style = root.style, names = ['width', 'height'];
  const before = names.map(name => [name, style.getPropertyValue(name), style.getPropertyPriority(name)]);
  const set = (name, value) => style.setProperty(name, value, 'important');
  set('width', 'min-content');
  set('height', 'max-content');
  let box = root.getBoundingClientRect();
  if (box.width > 800) {
    set('width', '800px');
    box = root.getBoundingClientRect();
  }
  before.forEach(([name, value, priority]) => value ? style.setProperty(name, value, priority) : style.removeProperty(name));
  return [Math.ceil(box.width), Math.ceil(box.height)];
})()"#;

/// The size in [`MEASURE`]'s answer, within Chrome's limits.
fn size_in(answer: &str) -> Option<[f64; 2]> {
    let [width, height] = serde_json::from_str::<Option<[f64; 2]>>(answer).ok()??;
    Some([width.clamp(SMALLEST, LARGEST[0]), height.clamp(SMALLEST, LARGEST[1])])
}

thread_local! {
    /// Timers of [`measure_later`]: the pane and its number, by timer.
    static DUE: RefCell<HashMap<usize, (String, u64)>> = RefCell::default();
}

fn measure_later(id: &str, gen: u64, ms: u32) {
    let timer = unsafe { SetTimer(None, 0, ms, Some(on_timer)) };
    if timer != 0 {
        DUE.with(|d| d.borrow_mut().insert(timer, (id.to_string(), gen)));
    }
}

unsafe extern "system" fn on_timer(_: HWND, _: u32, timer: usize, _: u32) {
    let _ = unsafe { KillTimer(None, timer) };
    let due = DUE.with(|d| d.borrow_mut().remove(&timer));
    if let Some((id, gen)) = due {
        measure(&id, gen);
    }
}

/// Note how big the window's content is, and tell its page when that changed. Nothing for a pane that
/// is closed by now.
fn measure(id: &str, gen: u64) {
    let Some(page) = with(|p| p.live(id, gen).and_then(|x| x.webview.clone())) else { return };
    let key = id.to_string();
    let done = ExecuteScriptCompletedHandler::create(Box::new(move |res: windows::core::Result<()>, answer: String| {
        let Some(size) = res.ok().and_then(|()| size_in(&answer)) else { return Ok(()) };
        let (changed, has_it) = with(|p| p.live(&key, gen).map(|x| (std::mem::replace(&mut x.size, size) != size, x.css[2..] == size))).unwrap_or_default();
        if changed {
            super::push_state(&key);
            if has_it {
                super::apply(&key); // no new place comes: out of its first layout
            }
        }
        Ok(())
    }));
    let _ = unsafe { page.ExecuteScript(&HSTRING::from(MEASURE), &done) };
}

/// Hook an extension's pane: which site the person is on (`Pane::opened_by`), its size, and that its
/// window closes when the person clicks elsewhere.
pub(super) unsafe fn watch(id: &str, gen: u64, ctrl: &ICoreWebView2Controller, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let popup = is_popup(id);
    let site = with(|p| p.live(id, gen).map(|x| x.opened_by.clone())).unwrap_or_default();
    let added = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
    webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(tabs_script(popup, &site)), &added)?;
    let mut token = Default::default();
    let (key, mut first) = (id.to_string(), true);
    let loaded = NavigationCompletedEventHandler::create(Box::new(move |page: Option<ICoreWebView2>, _| {
        if let Some(page) = page.filter(|_| std::mem::take(&mut first)) {
            load_again_without_tabs(&page);
        }
        if popup {
            measure(&key, gen);
            MEASURE_AT_MS.iter().for_each(|ms| measure_later(&key, gen, *ms));
        }
        Ok(())
    }));
    webview.add_NavigationCompleted(&loaded, &mut token)?;
    if !popup {
        return Ok(());
    }
    let key = id.to_string();
    let left = FocusChangedEventHandler::create(Box::new(move |_, _| {
        // The engine says it too when the extension's page takes the place of the empty first one.
        if !has_keyboard(&key, gen) {
            super::popup::close_window(&key, gen);
        }
        Ok(())
    }));
    ctrl.add_LostFocus(&left, &mut token)
}

/// Is the keyboard in this pane? The engine's window in it is another program's, but a window in one
/// of ours shares its keyboard with us.
fn has_keyboard(id: &str, gen: u64) -> bool {
    let host = with(|p| p.live(id, gen).map(|x| x.host));
    host.is_some_and(|host| unsafe { IsChild(host, GetFocus()) }.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "ddkjiahejlhfcafbddmgiahcphecmpfh";
    const OTHER: &str = "nngceckbapebfimnlniiiahkandclblb";

    /// What `ducky-extension:<ID>/<what>` means with this manifest.
    fn page(what: &str, manifest: Value) -> Result<String, String> {
        page_of(&format!("{SCHEME}{ID}/{what}"), |id| {
            assert_eq!(id, ID);
            Some(manifest)
        })
        .map(|page| {
            assert_eq!(page.extension, ID);
            page.url
        })
    }

    fn own(path: &str) -> String {
        format!("chrome-extension://{ID}/{path}")
    }

    #[test]
    fn an_address_means_the_page_the_manifest_names() {
        let all = json!({"action": {"default_popup": "popup.html"}, "options_ui": {"page": "/ui/options.html?a=1#b"}, "options_page": "old.html"});
        assert_eq!(page("popup", all.clone()), Ok(own("popup.html")));
        assert_eq!(page("options", all), Ok(own("ui/options.html?a=1#b")));
        assert_eq!(page("options", json!({"options_page": "./old.html"})), Ok(own("old.html")));
        assert_eq!(page("page/a/b.html?x=../y#z", json!({})), Ok(own("a/b.html?x=../y#z")));
    }

    #[test]
    fn what_isnt_there_is_said() {
        assert_eq!(page("popup", json!({"action": {}})), Err(NO_WINDOW.into()));
        assert_eq!(page("popup", json!({"action": {"default_popup": ""}})), Err(NO_WINDOW.into()));
        assert_eq!(page("options", json!({})), Err(NO_OPTIONS.into()));
        assert_eq!(page_of(&format!("{SCHEME}{ID}/popup"), |_| None), Err(OFF.into()));
        for what in ["", "popup/x", "other", "page"] {
            assert_eq!(page(what, json!({})), Err(NO_PAGE.into()), "{what}");
        }
        for bad in [ID.to_uppercase(), ID[1..].to_string(), format!("{ID}a"), "z".repeat(32), String::new()] {
            let asked = page_of(&format!("{SCHEME}{bad}/popup"), |_| panic!("{bad} is no id"));
            assert_eq!(asked, Err(NO_PAGE.into()));
        }
        assert!(page_of(&own("popup.html"), |_| panic!("not the plugin's word for it")).is_err());
    }

    #[test]
    fn a_path_stays_in_the_extension() {
        for path in ["", "../x", "a/../../x", "a/%2E%2e/x", "a/.%2e", "//evil.example/x", "https://evil.example/", "javascript:1", "a\\b", ".\t./x", "?a", "#a"] {
            assert_eq!(page(&format!("page/{path}"), json!({})), Err(NO_PAGE.into()), "{path}");
            if !path.is_empty() {
                assert_eq!(page("popup", json!({"action": {"default_popup": path}})), Err(NO_PAGE.into()), "{path}");
            }
        }
    }

    #[test]
    fn a_pane_keeps_to_its_own_extension() {
        for url in [own("popup.html"), own(""), own("a?b#c"), "about:blank".into()] {
            assert!(may_go(ID, &url), "{url}");
        }
        for url in [
            format!("chrome-extension://{OTHER}/popup.html"),
            format!("chrome-extension://{ID}.evil/"),
            format!("chrome-extension://{ID}"),
            format!("chrome-extension://{ID}@evil/"),
            format!("chrome-extension://{}/", ID.to_uppercase()),
            format!("https://{ID}/"),
            "https://example.com/".into(),
            "about:blank#x".into(),
            "chrome://settings/".into(),
            String::new(),
        ] {
            assert!(!may_go(ID, &url), "{url}");
        }
        assert!(!may_go("", "chrome-extension:///x"));
    }

    #[test]
    fn a_page_of_its_own_has_an_address_and_back() {
        let address = as_address(ID, &own("a/b.html?x=1#y")).unwrap();
        assert_eq!(address, format!("ducky-extension:{ID}/page/a/b.html?x=1#y"));
        assert_eq!(page_of(&address, |_| Some(json!({}))).unwrap().url, own("a/b.html?x=1#y"));
        assert_eq!(as_address("", &own("a.html")), None);
        assert_eq!(as_address(OTHER, &own("a.html")), None);
        assert_eq!(as_address(ID, &own("")), None);
        assert_eq!(as_address(ID, "https://example.com/"), None);
    }

    #[test]
    fn only_the_window_under_the_button_is_a_popup() {
        assert!(is_popup("plugin:browser:browser::xpopup"));
        assert!(!is_popup("plugin:browser:browser::t1") && !is_popup("xpopup"));
    }

    #[test]
    fn the_script_knows_the_site_and_nothing_of_it_runs() {
        let site = r#"https://example.com/"%POPUP%"';alert(1)//"#;
        let script = tabs_script(true, site);
        assert!(script.contains(&format!("popup = true, site = {};", json!(site))), "{script}");
        assert!(tabs_script(false, "").contains(r#"popup = false, site = "";"#));
    }

    #[test]
    fn a_window_is_as_big_as_in_chrome() {
        assert_eq!(size_in("[320,240]"), Some([320.0, 240.0]));
        assert_eq!(size_in("[1,2]"), Some([25.0, 25.0]));
        assert_eq!(size_in("[5000,5000]"), Some([800.0, 600.0]));
        for none in ["null", "", "{}", "[1]"] {
            assert_eq!(size_in(none), None, "{none}");
        }
    }
}
