//! The Browser on a real WebView2: a window that is never shown, an app data folder of its own
//! and a small website on 127.0.0.1. Tests with stand-ins passed for weeks while every website
//! login was lost at each restart; these sign in, quit and open again, as a person does.
//!
//! Each starts a browser, so a plain `cargo test` leaves them out:
//! `cargo test -p ducky-launcher --lib live_ -- --ignored --test-threads=1`.
//!
//! A child of `browser_pane.rs`, so the panes run exactly as in the app.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use backend::api::account::vault::{browser_running, forget_unlocked_logins};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

use super::super::{create_msg_window, with as ui, UiHost};
use super::*;

const TAB: &str = "plugin:browser:browser::t1";
const ALICE: &str = "a_1111111111111111";
const BOB: &str = "a_2222222222222222";
const KEPT: &str = "DONE cookie=kept session=kept storage=kept database=kept";
/// Kept, after the browser was closed in between: a cookie without an end date is gone then.
const BACK: &str = "DONE cookie=kept session=lost storage=kept database=kept";
const LOST: &str = "DONE cookie=lost session=lost storage=lost database=lost";

/// Signs in: a cookie that lasts, one without an end date, localStorage and IndexedDB.
const LOGIN: &str = r#"<!doctype html><title>x</title><script>
localStorage.setItem('token','abc');
const r=indexedDB.open('d',1);r.onupgradeneeded=()=>r.result.createObjectStore('s');
r.onsuccess=()=>{const t=r.result.transaction('s','readwrite');t.objectStore('s').put('tok','k');
t.oncomplete=()=>{document.title='DONE signed in'}};</script>"#;
/// Says what of that sign-in is still there (`COOKIES` is the request's Cookie header).
const SHOW: &str = r#"<!doctype html><title>x</title><script>
const kept=(name,yes)=>name+'='+(yes?'kept':'lost'),seen='COOKIES';
const r=indexedDB.open('d',1);r.onupgradeneeded=()=>r.result.createObjectStore('s');
r.onsuccess=()=>{const q=r.result.transaction('s').objectStore('s').get('k');q.onsuccess=()=>{
document.title=['DONE',kept('cookie',seen.includes('lasting=')),kept('session',seen.includes('sess=')),
kept('storage',localStorage.getItem('token')),kept('database',q.result)].join(' ')}};</script>"#;

const MARKER: &str = "<!doctype html><title>x</title><script>document.title='DONE marker='+window.__duckyBrowserTab</script>";
/// Everything on it is one button; a click and typed text show in its title.
const BUTTON: &str = r#"<!doctype html><title>DONE ready</title><body style="margin:0"><input id="i" style="width:100vw;height:100vh" autofocus
onclick="document.title='DONE clicked'" oninput="document.title='DONE typed '+this.value">"#;

/// Calls a program on this PC (`?port=`), as a bad ad would.
const CALL: &str = r#"<!doctype html><title>x</title><script>
fetch('http://127.0.0.1:'+new URLSearchParams(location.search).get('port')+'/hit',{mode:'no-cors'})
.then(()=>document.title='DONE reached',()=>document.title='DONE refused')</script>"#;
const CAMERA: &str = r#"<!doctype html><title>x</title><script>
navigator.mediaDevices.getUserMedia({video:true}).then(()=>document.title='DONE camera on',e=>document.title='DONE '+e.name)</script>"#;

/// The website: every host name the pages use leads here (`more_args`), never to the internet.
struct Site {
    port: u16,
    /// The paths asked for.
    hits: Arc<Mutex<Vec<String>>>,
}

impl Site {
    fn start() -> Site {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&hits);
        std::thread::spawn(move || {
            for conn in server.incoming().flatten() {
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || serve(conn, &seen));
            }
        });
        Site { port, hits }
    }

    fn was_asked(&self, path: &str) -> bool {
        self.hits.lock().unwrap().iter().any(|hit| hit == path)
    }
}

fn serve(mut conn: TcpStream, hits: &Mutex<Vec<String>>) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let (mut head, mut buf) = (Vec::new(), [0u8; 4096]);
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match conn.read(&mut buf) {
            Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
    let header = |name: &str| {
        let line = head.lines().find(|l| l.to_ascii_lowercase().starts_with(&format!("{name}:")));
        line.and_then(|l| l.split_once(':')).map_or(String::new(), |(_, v)| v.trim().to_string())
    };
    hits.lock().unwrap().push(path.clone());
    let (extra, body) = match path.as_str() {
        "/login" => ("Set-Cookie: lasting=1; Max-Age=864000; HttpOnly; Path=/\r\nSet-Cookie: sess=1; HttpOnly; Path=/\r\n", LOGIN.to_string()),
        "/show" => ("", SHOW.replace("COOKIES", &header("cookie"))),
        "/marker" => ("", MARKER.to_string()),
        "/button" => ("", BUTTON.to_string()),
        "/call" => ("", CALL.to_string()),
        "/camera" => ("", CAMERA.to_string()),
        "/file" => ("Content-Disposition: attachment; filename=\"duck.txt\"\r\n", "quack".to_string()),
        _ => ("", "<title>DONE</title>".to_string()),
    };
    let _ = conn.write_all(
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nConnection: close\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len())
            .as_bytes(),
    );
}

thread_local! {
    static MORE_ARGS: RefCell<String> = const { RefCell::new(String::new()) };
    /// Page calls answered, by call id.
    static ANSWERS: RefCell<HashMap<String, Value>> = RefCell::default();
}

/// `ui::answer` passes every answer here: a test has no app page to get it.
pub(in super::super) fn answered(id: &str, outcome: &Result<Value, String>) {
    let value = outcome.clone().unwrap_or_else(|why| json!({"ok": false, "error": why}));
    ANSWERS.with(|a| a.borrow_mut().insert(id.to_string(), value));
}

/// A page call and its answer, given at once or when WebView2 has it.
fn ask(name: &str, args: &[Value]) -> Value {
    let id = format!("live-{}", unique());
    assert!(call(&id, name, args), "{name} is no pane call");
    let answer = wait_for(Duration::from_secs(30), || ANSWERS.with(|a| a.borrow_mut().remove(&id)));
    answer.unwrap_or_else(|| panic!("no answer to {name}"))
}

fn devtools_on(tab: &str, method: &str, params: Value) -> Value {
    ask("browser_pane_command", &[json!(tab), json!("devtools"), json!({"method": method, "params": params})])
}

/// The test's own browser flags, after the product's.
pub(super) fn more_args() -> String {
    MORE_ARGS.with(|a| a.borrow().clone())
}

/// Run this thread's window messages, which WebView2 answers through, until `done` has a value.
fn wait_for<T>(limit: Duration, mut done: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + limit;
    loop {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&msg) };
        }
        if let Some(v) = done() {
            return Some(v);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One test's PC: Ducky's data folder and the website, both gone when the test ends.
struct Pc {
    local: PathBuf,
    site: Site,
}

impl Pc {
    fn new() -> Pc {
        Pc::with_args(|_| String::new())
    }

    /// `more(port)`: browser flags for this test beside the product's.
    fn with_args(more: impl FnOnce(u16) -> String) -> Pc {
        let local = std::env::temp_dir().join(format!("ducky-browser-live-{}-{}", std::process::id(), unique()));
        std::fs::create_dir_all(&local).unwrap();
        // Everything below finds its folders from here: never this PC's own Ducky.
        std::env::set_var("LOCALAPPDATA", &local);
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let site = Site::start();
        let port = site.port;
        let more = more(port);
        MORE_ARGS.set(format!(r#" --host-resolver-rules="MAP * 127.0.0.1:{port}, EXCLUDE 127.0.0.1, EXCLUDE localhost" {more}"#));
        let pc = Pc { local, site };
        pc.start();
        pc
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.site.port)
    }

    /// Ducky's window side, as after a start: nothing open yet, a window nobody sees, and the
    /// backend's word that nobody is signed in.
    fn start(&self) {
        drop(UiHost::new(Vec::new()));
        let wake = create_msg_window().unwrap();
        let main = unsafe {
            CreateWindowExW(WS_EX_NOACTIVATE, w!("STATIC"), PCWSTR::null(), WS_POPUP, 0, 0, 1200, 800, None, None, None, None).unwrap()
        };
        ui(|u| (u.msg_hwnd, u.main) = (wake, Some(main)));
        account_is(LOCAL);
    }

    /// Open `path` of the website (or a whole address) in a page tab and wait for its answer:
    /// its title, once it says DONE. `logins`: the Browser's setting.
    fn page(&self, tab: &str, path: &str, logins: &str) -> String {
        let url = if path.starts_with('/') { self.url(path) } else { path.to_string() };
        with(|p| p.get(tab).map(|x| x.title.clear()));
        let answer = open(tab, &url, "main", logins);
        assert_eq!(answer["ok"], json!(true), "{answer}");
        with(|p| p.get(tab).map(|x| x.take_focus = false)); // never this PC's focus
        set_bounds(tab, [0.0, 0.0, 1200.0, 800.0], [1200.0, 800.0], true, "", Vec::new());
        self.answer(tab)
    }

    /// The tab goes to the background, as when the person looks at another one.
    fn hide(&self, tab: &str) {
        set_bounds(tab, [0.0; 4], [1200.0, 800.0], false, "hidden", Vec::new());
    }

    /// The next page's answer in a tab.
    fn answer(&self, tab: &str) -> String {
        let title = wait_for(Duration::from_secs(60), || {
            let (title, failed) = with(|p| p.get(tab).map(|x| (x.title.clone(), x.failed.clone())))?;
            assert_eq!(failed, "", "{tab}");
            title.starts_with("DONE").then_some(title)
        });
        title.unwrap_or_else(|| panic!("no answer: {:?}", with(|p| p.get(tab).map(|x| x.state()))))
    }

    /// Close every page and wait until the browser let go of its folder. False: it never did.
    fn quit(&self) -> bool {
        let gone = with(std::mem::take);
        for pane in gone.list {
            destroy(pane);
        }
        drop(gone.env);
        for window in ui(|u| [u.main.take(), Some(std::mem::take(&mut u.msg_hwnd))]).into_iter().flatten().flatten() {
            let _ = unsafe { DestroyWindow(window) };
        }
        wait_for(Duration::from_secs(20), || (!folders(&self.local).iter().any(|f| browser_running(f))).then_some(())).is_some()
    }

    /// Quit Ducky and start it again.
    fn restart(&self) {
        assert!(self.quit(), "the browser never closed");
        self.start();
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        self.quit();
        // The browser's last files go a moment after it let go of the folder.
        wait_for(Duration::from_secs(10), || std::fs::remove_dir_all(&self.local).is_ok().then_some(()));
    }
}

fn unique() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Every account's profile folder under this test's app data.
fn folders(local: &Path) -> Vec<PathBuf> {
    let list = std::fs::read_dir(local.join("UEFN-Ducky").join("browser_logins"));
    list.into_iter().flatten().flatten().map(|e| e.path()).collect()
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_saved_login_survives_restart() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert!(pc.quit(), "the browser never closed");
    // A Ducky before this one, started in between, deletes the logins it finds in its own folder.
    forget_unlocked_logins();
    pc.start();
    assert_eq!(pc.page(TAB, "/show", "keep"), BACK);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_private_forgets() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "private"), "DONE signed in");
    assert_eq!(pc.page(TAB, "/show", "private"), KEPT);
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "private"), LOST);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_two_accounts_see_only_their_own_logins() {
    let pc = Pc::new();
    account_is(ALICE);
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    account_is(BOB);
    assert!(with(|p| p.list.is_empty()), "Alice's page closed with her account");
    assert_eq!(pc.page(TAB, "/show", "keep"), LOST);
    account_is(ALICE);
    assert_eq!(pc.page(TAB, "/show", "keep"), BACK);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_first_sign_in_keeps_logins() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
    with(|p| p.get(TAB).map(|x| x.title.clear()));
    account_is(ALICE);
    assert_eq!(pc.answer(TAB), BACK, "the open page came back signed in");
    assert_eq!(folders(&pc.local).len(), 1, "the signed-out folder became the account's");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_pages_wait_until_the_account_is_known() {
    let pc = Pc::new();
    with(|p| p.account = None);
    assert_eq!(open(TAB, &pc.url("/login"), "main", "keep")["ok"], json!(true));
    assert!(wait_for(Duration::from_secs(2), || with(|p| p.get(TAB).filter(|x| x.ready).map(|_| ()))).is_none());
    assert!(folders(&pc.local).is_empty(), "no folder is guessed");
    account_is(ALICE);
    assert_eq!(pc.answer(TAB), "DONE signed in");
    assert_eq!(folders(&pc.local), [pc.local.join("UEFN-Ducky").join("browser_logins").join(ALICE)]);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_other_plugins_see_no_login() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page("plugin:maps:map", "/show", "keep"), LOST);
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_cookie_dump_is_refused() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    for method in ["Network.getAllCookies", "Network.getCookies", "Storage.getCookies"] {
        let refused = devtools_on(TAB, method, json!({}));
        assert_eq!(refused, json!({"ok": false, "error": format!("DevTools method not allowed: {method}")}));
    }
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_agent_tools_still_work() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/button", "keep"), "DONE ready");
    let read = devtools_on(TAB, "Runtime.evaluate", json!({"expression": "Promise.resolve(location.pathname)", "awaitPromise": true, "returnByValue": true}));
    assert_eq!(read["reply"]["result"]["value"], json!("/button"), "{read}");
    let title = || with(|p| p.get(TAB).map(|x| x.title.clone())).unwrap_or_default();
    // As the Browser plugin clicks (`_focused`, `_click_ref`).
    assert_eq!(devtools_on(TAB, "Emulation.setFocusEmulationEnabled", json!({"enabled": true}))["ok"], json!(true));
    for (kind, button) in [("mouseMoved", "none"), ("mousePressed", "left"), ("mouseReleased", "left")] {
        let mouse = json!({"type": kind, "x": 100, "y": 100, "button": button, "clickCount": 1});
        assert_eq!(devtools_on(TAB, "Input.dispatchMouseEvent", mouse)["ok"], json!(true));
    }
    assert!(wait_for(Duration::from_secs(10), || (title() == "DONE clicked").then_some(())).is_some(), "{}", title());
    assert_eq!(devtools_on(TAB, "Input.insertText", json!({"text": "duck"}))["ok"], json!(true));
    assert!(wait_for(Duration::from_secs(10), || (title() == "DONE typed duck").then_some(())).is_some(), "{}", title());
    let shot = devtools_on(TAB, "Page.captureScreenshot", json!({"format": "png"}));
    assert!(shot["reply"]["data"].as_str().is_some_and(|png| png.len() > 1000), "{shot}");
}

fn refused_in(tab: &str) -> String {
    with(|p| p.get(tab).map(|x| x.refused.clone())).unwrap_or_default()
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_public_page_cannot_reach_localhost() {
    // The website counts as one on the internet, over https; the other program is plainly local.
    let pc = Pc::with_args(|port| {
        format!("--ip-address-space-overrides=127.0.0.1:{port}=public --unsafely-treat-insecure-origin-as-secure=http://news.example")
    });
    let program = Site::start();
    let page = format!("http://news.example/call?port={}", program.port);
    assert_eq!(pc.page(TAB, &page, "keep"), "DONE refused");
    assert!(!program.was_asked("/hit"));
    assert_eq!(refused_in(TAB), "this PC and its network");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_localhost_page_reaches_localhost() {
    let pc = Pc::new();
    let own_server = Site::start();
    assert_eq!(pc.page(TAB, &format!("/call?port={}", own_server.port), "keep"), "DONE reached");
    assert!(own_server.was_asked("/hit"));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_hidden_page_gets_no_camera() {
    let pc = Pc::with_args(|_| "--use-fake-device-for-media-stream".into());
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    pc.hide(TAB);
    with(|p| p.get(TAB).map(|x| x.title.clear()));
    navigate(TAB, &pc.url("/camera"));
    pc.hide(TAB); // going somewhere shows the tab
    assert_eq!(pc.answer(TAB), "DONE NotAllowedError");
    assert_eq!(refused_in(TAB), "camera");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_only_a_page_on_screen_downloads() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let folder = pc.local.join("Downloads");
    std::fs::create_dir_all(&folder).unwrap();
    let page = with(|p| p.get(TAB).and_then(|x| x.webview.clone())).unwrap();
    unsafe { page.cast::<ICoreWebView2_13>().unwrap().Profile().unwrap().SetDefaultDownloadFolderPath(&HSTRING::from(folder.as_os_str())) }.unwrap();
    navigate(TAB, &pc.url("/file"));
    pc.hide(TAB);
    assert!(wait_for(Duration::from_secs(20), || (refused_in(TAB) == "downloading duck.txt").then_some(())).is_some(), "{}", refused_in(TAB));
    // Edge makes its temporary file before it asks: that one goes again.
    let empty = || (std::fs::read_dir(&folder).unwrap().count() == 0).then_some(());
    assert!(wait_for(Duration::from_secs(10), empty).is_some(), "nothing is saved");
    assert_eq!(pc.page(TAB, "/show", "keep"), LOST);
    navigate(TAB, &pc.url("/file"));
    let saved = || std::fs::read_to_string(folder.join("duck.txt")).ok().filter(|text| text == "quack");
    assert!(wait_for(Duration::from_secs(20), saved).is_some(), "a page on screen saves its file");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_marker_only_on_this_pcs_own_pages() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/marker", "keep"), "DONE marker=true");
    assert_eq!(pc.page(TAB, "http://news.example/marker", "keep"), "DONE marker=undefined");
}
