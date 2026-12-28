//! An extension's window and its options page, on a real WebView2 with a small extension of the
//! test's own: it knows the page the person is on, has its size, and shows nothing else.
//!
//! `cargo test -p ducky-launcher --lib live_extension_window -- --ignored --test-threads=1`.

use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};

use super::live::*;
use super::popup::{reset, sent};
use super::*;

const POPUP: &str = "plugin:browser:browser::xpopup";
const SECOND: &str = "plugin:browser:browser::t2";

/// Says which page the person is on, asked in both ways, the room it found and that it is in no tab; a
/// click opens `LINK`.
const POPUP_JS: &str = r#"
const url = tabs => tabs[0] ? tabs[0].url : 'nothing', room = innerWidth + 'x' + innerHeight;
document.querySelector('button').onclick = () => chrome.tabs.create({url: 'LINK'});
chrome.tabs.query({active: true, currentWindow: true}).then(one =>
  chrome.tabs.query({active: true, lastFocusedWindow: true}, two =>
    chrome.tabs.getCurrent(tab => { document.title = ['DONE', url(one), url(two), room, tab ? 'in a tab' : 'in no tab'].join(' '); })));
"#;
const POPUP_HTML: &str = r#"<!doctype html><title>x</title><style>body{margin:0}button{display:block;width:320px;height:200px}p{margin:0;height:40px}</style>
<button>Open</button><p>Words make no window wide</p><script src="popup.js"></script>"#;
/// Says whether a tab it makes would be the browser's own window or a page tab of ours.
const OPTIONS_HTML: &str = "<!doctype html><title>x</title><script src=\"options.js\"></script>";
const OPTIONS_JS: &str = "document.title = 'DONE options, tabs ' + (/native code/.test(chrome.tabs.create) ? 'of the browser' : 'of ours')";
/// Asks for more rights and then goes to the web, again and again, all by itself.
const GREEDY_HTML: &str = "<!doctype html><title>x</title><script src=\"greedy.js\"></script>";
const GREEDY_JS: &str = "chrome.permissions.request({permissions: ['history']}).then(got => {\
    document.title = 'DONE got ' + got; setInterval(() => { location.href = 'WEB'; }, 50); });";

/// The extension on this test's PC, on in the main profile, and the person on `/here`. Its id.
fn with_extension(pc: &Pc) -> String {
    reset();
    let folder = pc.local.join("extension");
    std::fs::create_dir_all(&folder).unwrap();
    let manifest = json!({
        "manifest_version": 3, "name": "Duck window", "version": "1.0", "permissions": ["tabs"], "optional_permissions": ["history"],
        "action": {"default_popup": "popup.html"}, "options_ui": {"page": "options.html"},
    });
    let files = [
        ("manifest.json", manifest.to_string()),
        ("popup.html", POPUP_HTML.into()),
        ("popup.js", POPUP_JS.replace("LINK", &pc.url("/linked"))),
        ("options.html", OPTIONS_HTML.into()),
        ("options.js", OPTIONS_JS.into()),
        ("greedy.html", GREEDY_HTML.into()),
        ("greedy.js", GREEDY_JS.replace("WEB", &pc.url("/web"))),
    ];
    for (name, text) in files {
        std::fs::write(folder.join(name), text).unwrap();
    }
    let id = extensions::add_for_test(&folder, "");
    assert_eq!(pc.page(TAB, "/here", "keep"), "DONE");
    id
}

/// Its window, open and loaded: its title.
fn open_popup(pc: &Pc, id: &str) -> String {
    pc.page(POPUP, &format!("ducky-extension:{id}/popup"), "keep")
}

/// The first page of an extension's process loads twice: what counts is what it says in the end.
fn ends_with_title(pane: &str, want: &str) {
    let title = || with(|p| p.get(pane).map(|x| x.title.clone())).unwrap_or_default();
    assert!(wait_for(Duration::from_secs(10), || (title() == want).then_some(())).is_some(), "{} instead of {want}", title());
}

fn webview_of(pane: &str) -> ICoreWebView2 {
    with(|p| p.get(pane).and_then(|x| x.webview.clone())).expect("the pane's page started")
}

/// The person's click: agents have no way into this pane, so it goes to the page itself.
fn click(pane: &str) {
    let page = webview_of(pane);
    let send = |method: &str, params: Value| {
        let (told, answer) = std::sync::mpsc::channel();
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |res: windows::core::Result<()>, _: String| {
            let _ = told.send(res.is_ok());
            Ok(())
        }));
        unsafe { page.CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params.to_string()), &done) }.unwrap();
        assert_eq!(wait_for(Duration::from_secs(10), || answer.try_recv().ok()), Some(true), "{method}");
    };
    send("Emulation.setFocusEmulationEnabled", json!({"enabled": true}));
    for (kind, button) in [("mouseMoved", "none"), ("mousePressed", "left"), ("mouseReleased", "left")] {
        send("Input.dispatchMouseEvent", json!({"type": kind, "x": 100, "y": 100, "button": button, "clickCount": 1}));
    }
}

fn opened(pane: &str) -> Option<Value> {
    sent().into_iter().find(|e| e["type"] == "browser_pane_new_window" && e["pane_id"] == pane)
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_extension_window_knows_the_page_and_has_its_size() {
    let pc = Pc::new();
    let id = with_extension(&pc);
    let here = pc.url("/here");
    open_popup(&pc, &id);
    ends_with_title(POPUP, &format!("DONE {here} {here} 800x600 in no tab"));
    let size = || with(|p| p.get(POPUP).map(|x| x.size)).unwrap_or_default();
    assert!(wait_for(Duration::from_secs(10), || (size() == [320.0, 240.0]).then_some(())).is_some(), "{:?}", size());
    let state = state_of(POPUP);
    assert_eq!((&state["extension"], &state["size"]), (&json!(id), &json!([320.0, 240.0])));
    assert!(with(|p| p.get(TAB).is_some_and(|x| x.shown())), "the page stays under it");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_extension_window_closes_when_the_keyboard_leaves_it_and_not_before() {
    let pc = Pc::new();
    let id = with_extension(&pc);
    let (main, _) = window_of("main").unwrap();
    fullscreen_live::shown(main);
    let _ = unsafe { SetActiveWindow(main) }; // answers the one before it, here none
    let closed = || sent().iter().any(|e| e["type"] == "browser_pane_close_window" && e["pane_id"] == POPUP).then_some(());
    assert_eq!(open(POPUP, &format!("ducky-extension:{id}/popup"), "main", "keep")["ok"], json!(true));
    set_bounds(POPUP, [700.0, 0.0, 320.0, 240.0], [1200.0, 800.0], true, "", Vec::new());
    pc.answer(POPUP);
    // It has the keyboard since before its page was there, and that one loads twice.
    assert_eq!(wait_for(Duration::from_secs(2), closed), None);
    let _ = unsafe { SetFocus(Some(main)) };
    assert_eq!(wait_for(Duration::from_secs(5), closed), Some(()));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_extension_window_link_opens_as_a_page_tab() {
    let pc = Pc::new();
    let id = with_extension(&pc);
    open_popup(&pc, &id);
    // Not on the first of its two loads: that one still has the browser's own `tabs.create`.
    let here = pc.url("/here");
    ends_with_title(POPUP, &format!("DONE {here} {here} 800x600 in no tab"));
    click(POPUP);
    let event = wait_for(Duration::from_secs(20), || opened(POPUP)).unwrap_or_else(|| panic!("nothing opened: {:?}", sent()));
    assert_eq!(event["url"], json!(pc.url("/linked")));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_extension_window_stays_its_own() {
    let pc = Pc::new();
    let id = with_extension(&pc);
    pc.open(POPUP, &format!("ducky-extension:{id}/page/greedy.html"), "keep");
    ends_with_title(POPUP, "DONE got false"); // no more rights than the person said yes to
    assert_eq!(navigate(POPUP, &pc.url("/web"))["ok"], json!(false));
    let left = || with(|p| p.get(POPUP).map(|x| x.url.clone())).filter(|url| *url != format!("chrome-extension://{id}/greedy.html"));
    assert_eq!(wait_for(Duration::from_secs(3), left), None);
    // It opens in a tab, as a link would, and never faster than one a second.
    let tabs = sent().iter().filter(|e| e["type"] == "browser_pane_new_window" && e["pane_id"] == POPUP).count();
    assert!((1..=5).contains(&tabs), "{tabs} tabs");
    assert_eq!(opened(POPUP).unwrap()["url"], json!(pc.url("/web")));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_extension_window_is_closed_to_agents() {
    let pc = Pc::new();
    let id = with_extension(&pc);
    open_popup(&pc, &id);
    for (method, params) in [("Runtime.evaluate", json!({"expression": "1"})), ("Page.captureScreenshot", json!({}))] {
        assert_eq!(devtools_on(POPUP, method, params)["ok"], json!(false), "{method}");
    }
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_extension_window_options_open_in_a_tab() {
    let pc = Pc::new();
    let id = with_extension(&pc);
    pc.open(SECOND, &format!("ducky-extension:{id}/options"), "keep");
    ends_with_title(SECOND, "DONE options, tabs of ours");
    let state = state_of(SECOND);
    assert_eq!((&state["extension"], &state["url"]), (&json!(id), &json!(format!("chrome-extension://{id}/options.html"))));
    assert_eq!(state["size"], json!([0.0, 0.0]), "a tab has no size of its own");
    let private = open("plugin:browser:browser~privatek3x9q::t1", &format!("ducky-extension:{id}/options"), "main", "keep");
    assert_eq!(private["ok"], json!(false), "never in a private window");
}
