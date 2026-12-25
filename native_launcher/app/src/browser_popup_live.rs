//! Windows a page opens, on a real WebView2: a "Sign in with …" window that reports back to the
//! page that opened it and closes itself, as the big sign-in providers do.
//!
//! `cargo test -p ducky-launcher --lib live_popup -- --ignored --test-threads=1`.

use super::live::*;
use super::popup::{can_adopt, reset, sent};
use super::*;

/// The sign-in window: tells its opener and closes itself.
const SIGN_IN: &str = "<!doctype html><title>x</title><script>opener.postMessage('ok','*');window.close()</script>";
/// A window that stays open.
const STAY: &str = "<!doctype html><title>DONE popup</title>";
/// Opens a window while it loads, with no click.
const POP_ON_LOAD: &str = "<!doctype html><title>x</title><script>window.open('/stay');document.title='DONE loaded'</script>";

/// One big button that opens `popup`; the window's message sets the title to `report` (JS).
fn opener(popup: &str, report: &str) -> String {
    format!(
        r#"<!doctype html><title>DONE ready</title><body style="margin:0"><button style="width:100vw;height:100vh"
onclick="window.open('{popup}','signin','popup,width=400,height=500')">Sign in</button><script>
addEventListener('message',e=>{{if(e.data==='ok')document.title={report}}})</script>"#
    )
}

/// The person's click in the middle of the tab, as the Browser plugin clicks.
pub(super) fn click(tab: &str) {
    assert_eq!(devtools_on(tab, "Emulation.setFocusEmulationEnabled", json!({"enabled": true}))["ok"], json!(true));
    for (kind, button) in [("mouseMoved", "none"), ("mousePressed", "left"), ("mouseReleased", "left")] {
        let mouse = json!({"type": kind, "x": 100, "y": 100, "button": button, "clickCount": 1});
        assert_eq!(devtools_on(tab, "Input.dispatchMouseEvent", mouse)["ok"], json!(true));
    }
}

fn title(tab: &str) -> String {
    with(|p| p.get(tab).map(|x| x.title.clone())).unwrap_or_default()
}

fn wait_title(tab: &str, want: &str) {
    let seen = wait_for(Duration::from_secs(20), || (title(tab) == want).then_some(()));
    assert!(seen.is_some(), "{want:?}, got {:?}", title(tab));
}

/// The pane the tab's new window became, once its page was told.
fn adopted(tab: &str) -> Option<String> {
    let told = sent().into_iter().find(|e| e["type"] == "browser_pane_new_window" && e["pane_id"] == tab)?;
    told["adopted"].as_str().map(String::from)
}

fn wait_adopted(tab: &str) -> String {
    wait_for(Duration::from_secs(20), || adopted(tab)).unwrap_or_else(|| panic!("no window adopted: {:?}", sent()))
}

fn other_panes(tab: &str) -> Vec<String> {
    with(|p| p.list.iter().filter(|x| x.id != tab).map(|x| x.id.clone()).collect())
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_popup_sign_in_finishes() {
    reset();
    let pc = Pc::new();
    pc.site.set("/signin", "", &opener("/popup", "'DONE signed in'"));
    pc.site.set("/popup", "", SIGN_IN);
    assert_eq!(can_adopt(TAB), json!({"ok": true}));
    assert_eq!(pc.page(TAB, "/signin", "keep"), "DONE ready");
    click(TAB);
    wait_title(TAB, "DONE signed in");
    let popup = wait_adopted(TAB);
    assert!(popup.starts_with("plugin:browser:browser::p"), "{popup}");
    let closed = || sent().iter().any(|e| e["type"] == "browser_pane_close_window" && e["pane_id"] == popup.as_str());
    assert!(wait_for(Duration::from_secs(10), || closed().then_some(())).is_some(), "{:?}", sent());
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_popup_shares_the_logins() {
    reset();
    let pc = Pc::new();
    let report = "'DONE cookie='+(document.cookie.includes('popped=1')?'yes':'no')";
    pc.site.set("/signin", "", &opener("/popup", report));
    pc.site.set("/popup", "Set-Cookie: popped=1; Max-Age=600; Path=/\r\n", SIGN_IN);
    can_adopt(TAB);
    assert_eq!(pc.page(TAB, "/signin", "keep"), "DONE ready");
    click(TAB);
    wait_title(TAB, "DONE cookie=yes");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_popup_without_a_click_is_refused() {
    reset();
    let pc = Pc::new();
    pc.site.set("/pops", "", POP_ON_LOAD);
    pc.site.set("/stay", "", STAY);
    can_adopt(TAB);
    assert_eq!(pc.page(TAB, "/pops", "keep"), "DONE loaded");
    let refused = || with(|p| p.get(TAB).map(|x| x.refused.clone())).unwrap_or_default();
    assert!(wait_for(Duration::from_secs(10), || (refused() == "a popup").then_some(())).is_some(), "{:?}", refused());
    assert_eq!(other_panes(TAB), Vec::<String>::new());
    assert!(sent().iter().all(|e| e["type"] != "browser_pane_new_window"), "{:?}", sent());
    assert!(!pc.site.was_asked("/stay"));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_popup_that_is_an_ad_never_opens() {
    reset();
    let pc = Pc::new();
    pc.site.set("/pops", "", &opener("http://www.popads.net/ad", "'DONE'"));
    can_adopt(TAB);
    assert_eq!(pc.page(TAB, "/pops", "keep"), "DONE ready");
    click(TAB);
    assert!(wait_for(Duration::from_secs(3), || adopted(TAB)).is_none());
    assert_eq!(other_panes(TAB), Vec::<String>::new());

    // One that opens empty, as a sign-in's does, and turns into an ad: it closes.
    let later = "height=500').location='http://www.popads.net/later'";
    let page = opener("about:blank", "'DONE'").replace("height=500')", later).replace("DONE ready", "DONE again");
    pc.site.set("/later-pops", "", &page);
    assert_eq!(pc.page(TAB, "/later-pops", "keep"), "DONE again");
    click(TAB);
    let popup = wait_adopted(TAB);
    let closed = || sent().iter().any(|e| e["type"] == "browser_pane_close_window" && e["pane_id"] == popup.as_str());
    assert!(wait_for(Duration::from_secs(10), || closed().then_some(())).is_some(), "{:?}", sent());
    assert!(!pc.site.was_asked("/ad") && !pc.site.was_asked("/later"), "{:?}", pc.site.asked());
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_popup_only_for_a_file_closes_and_the_file_comes() {
    reset();
    let pc = Pc::new();
    let link = r#"<a href="/slow" target="_blank" style="display:block;width:100vw;height:100vh">Get it</a>"#;
    pc.site.set("/files", "", &format!(r#"<!doctype html><title>DONE ready</title><body style="margin:0">{link}"#));
    can_adopt(TAB);
    assert_eq!(pc.page(TAB, "/files", "keep"), "DONE ready");
    let folder = download_folder(&pc, TAB);
    click(TAB);
    // Its tab never got a place on the screen: the file may be faster.
    let popup = wait_adopted(TAB);
    let closed = || sent().iter().any(|e| e["type"] == "browser_pane_close_window" && e["pane_id"] == popup.as_str());
    assert!(wait_for(Duration::from_secs(20), || closed().then_some(())).is_some(), "{:?}", sent());
    close(&popup); // what the Browser does then
    slow_file_came(&folder, "slow.txt");
    pages_become(1);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_popup_in_a_private_page_is_private() {
    reset();
    let pc = Pc::new();
    pc.site.set("/signin", "", &opener("/stay", "'DONE'"));
    pc.site.set("/stay", "", STAY);
    can_adopt(TAB);
    assert_eq!(pc.page(TAB, "/signin", "private"), "DONE ready");
    click(TAB);
    let popup = wait_adopted(TAB);
    let ready = || with(|p| p.get(&popup).filter(|x| x.ready).map(|x| (x.private, x.webview.clone())));
    let (private, page) = wait_for(Duration::from_secs(20), ready).expect("the window's page started");
    assert!(private, "the pane is private");
    let profile = unsafe { page.unwrap().cast::<ICoreWebView2_13>().unwrap().Profile().unwrap() };
    assert!(read_bool(|b| unsafe { profile.IsInPrivateModeEnabled(b) }), "its browser profile is InPrivate");
    assert!(wait_for(Duration::from_secs(20), || pc.site.was_asked("/stay").then_some(())).is_some());
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_window_that_cant_adopt_gets_the_address() {
    reset();
    let pc = Pc::new();
    pc.site.set("/signin", "", &opener("/popup", "'DONE signed in'"));
    pc.site.set("/popup", "", SIGN_IN);
    assert_eq!(pc.page(TAB, "/signin", "keep"), "DONE ready");
    click(TAB);
    let told = || sent().into_iter().find(|e| e["type"] == "browser_pane_new_window");
    let event = wait_for(Duration::from_secs(20), told).expect("the page is told the address");
    assert_eq!(event, json!({"type": "browser_pane_new_window", "pane_id": TAB, "url": pc.url("/popup")}));
    assert_eq!(other_panes(TAB), Vec::<String>::new());
    assert!(!pc.site.was_asked("/popup"), "nothing opened it");
}
