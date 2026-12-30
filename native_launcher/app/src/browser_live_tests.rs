//! The Browser on a real WebView2: a window that is never shown, an app data folder of its own
//! and a small website on 127.0.0.1. Tests with stand-ins passed for weeks while every website
//! login was lost at each restart; these sign in, quit and open again, as a person does.
//!
//! Each starts a browser, so a plain `cargo test` leaves them out:
//! `cargo test -p ducky-launcher --lib live_ -- --ignored --test-threads=1`.
//!
//! A child of `browser_pane.rs`, so the panes run exactly as in the app.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use backend::api::account::vault::browser_running;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

use super::super::{create_msg_window, with as ui, UiHost};
// Every part's own live tests (`browser_*_live.rs`) take this harness.
pub(super) use super::wait_for;
use super::*;

pub(super) const TAB: &str = "plugin:browser:browser::t1";
pub(super) const ALICE: &str = "a_1111111111111111";
pub(super) const BOB: &str = "a_2222222222222222";
pub(super) const KEPT: &str = "DONE cookie=kept session=kept storage=kept database=kept";
pub(super) const LOST: &str = "DONE cookie=lost session=lost storage=lost database=lost";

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

/// Holds 200 MB, as a big web app does.
const HEAVY: &str = r#"<!doctype html><title>x</title><script>
window.keep=Array.from({length:200},(_,n)=>new Uint8Array(1048576).fill(n));document.title='DONE'</script>"#;

/// Bytes in each half of `/slow`: the engine says nothing of a file's first few.
const SLOW_HALF: usize = 300_000;

/// The website: every host name the pages use leads here (`more_args`), never to the internet.
#[derive(Clone, Default)]
pub(super) struct Site {
    pub(super) port: u16,
    /// What was asked for: `<host> <path and query>`.
    hits: Arc<Mutex<Vec<String>>>,
    /// A test's own pages: headers (each line ends in `\r\n`) and body, by path.
    pages: Arc<Mutex<HashMap<String, (String, String)>>>,
}

impl Site {
    pub(super) fn start() -> Site {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let site = Site { port: server.local_addr().unwrap().port(), ..Site::default() };
        let own = site.clone();
        std::thread::spawn(move || {
            for conn in server.incoming().flatten() {
                let site = own.clone();
                std::thread::spawn(move || serve(conn, &site));
            }
        });
        site
    }

    /// `path` answers with this from now on. `COOKIES` in the body is the request's Cookie header.
    pub(super) fn set(&self, path: &str, headers: &str, body: &str) {
        self.pages.lock().unwrap().insert(path.to_string(), (headers.to_string(), body.to_string()));
    }

    /// Every request so far, `<host> <path and query>`.
    pub(super) fn asked(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }

    pub(super) fn was_asked(&self, path: &str) -> bool {
        self.asked().iter().any(|hit| hit.split([' ', '?']).nth(1) == Some(path))
    }
}

fn serve(mut conn: TcpStream, site: &Site) {
    // The browser opens connections before it needs them. Closed after a few seconds, one can go
    // just as a frame is asked for on it, and the page would wait for that frame for ever.
    let _ = conn.set_read_timeout(Some(Duration::from_secs(60)));
    let (mut head, mut buf) = (Vec::new(), [0u8; 4096]);
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match conn.read(&mut buf) {
            Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let asked = head.split(' ').nth(1).unwrap_or("/").to_string();
    let path = asked.split('?').next().unwrap_or("/").to_string();
    let header = |name: &str| {
        let line = head.lines().find(|l| l.to_ascii_lowercase().starts_with(&format!("{name}:")));
        line.and_then(|l| l.split_once(':')).map_or(String::new(), |(_, v)| v.trim().to_string())
    };
    let host = header("host").split(':').next().unwrap_or_default().to_string();
    site.hits.lock().unwrap().push(format!("{host} {asked}"));
    if path == "/slow" {
        // A file in two halves, seconds apart.
        let half = vec![b'q'; SLOW_HALF];
        let _ = write!(conn, "HTTP/1.1 200 OK\r\nContent-Disposition: attachment; filename=\"slow.txt\"\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", 2 * SLOW_HALF);
        let _ = conn.write_all(&half);
        std::thread::sleep(Duration::from_secs(5));
        let _ = conn.write_all(&half);
        return;
    }
    let own = site.pages.lock().unwrap().get(&path).cloned();
    let (extra, body) = own.unwrap_or_else(|| {
        let (extra, body) = match path.as_str() {
            "/login" => ("Set-Cookie: lasting=1; Max-Age=864000; HttpOnly; Path=/\r\nSet-Cookie: sess=1; HttpOnly; Path=/\r\n", LOGIN),
            "/show" => ("", SHOW),
            "/marker" => ("", MARKER),
            "/button" => ("", BUTTON),
            "/call" => ("", CALL),
            "/camera" => ("", CAMERA),
            "/heavy" => ("", HEAVY),
            "/file" => ("Content-Disposition: attachment; filename=\"duck.txt\"\r\n", "quack"),
            _ => ("", "<title>DONE</title>"),
        };
        (extra.to_string(), body.to_string())
    });
    let body = body.replace("COOKIES", &header("cookie"));
    let cache = if extra.contains("Cache-Control:") { "" } else { "Cache-Control: no-store\r\n" };
    let status = if extra.contains("Location:") { "302 Found" } else { "200 OK" };
    let _ = conn.write_all(
        format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{cache}Connection: close\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len())
            .as_bytes(),
    );
}

thread_local! {
    static MORE_ARGS: RefCell<String> = const { RefCell::new(String::new()) };
    /// Page calls answered, by call id.
    static ANSWERS: RefCell<HashMap<String, Value>> = RefCell::default();
    /// What the person presses in Ducky's own box, and what the box asked them.
    static PRESSES_YES: Cell<bool> = const { Cell::new(false) };
    static ASKED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Stands in for the person at [`ask::show`].
pub(super) fn person_says(question: &str) -> bool {
    ASKED.with(|a| a.borrow_mut().push(question.to_string()));
    PRESSES_YES.get()
}

/// From now on the person presses Yes, or No (the default).
pub(super) fn person_presses(yes: bool) {
    PRESSES_YES.set(yes);
}

/// The questions the person was asked since the last look.
pub(super) fn questions() -> Vec<String> {
    ASKED.take()
}

/// `ui::answer` passes every answer here: a test has no app page to get it.
pub(in super::super) fn answered(id: &str, outcome: &Result<Value, String>) {
    let value = outcome.clone().unwrap_or_else(|why| json!({"ok": false, "error": why}));
    ANSWERS.with(|a| a.borrow_mut().insert(id.to_string(), value));
}

/// A page call and its answer, given at once or when WebView2 has it.
pub(super) fn ask(name: &str, args: &[Value]) -> Value {
    let id = format!("live-{}", unique());
    assert!(call(&id, name, args), "{name} is no pane call");
    later_answer(&id, Duration::from_secs(30))
}

/// The answer to the page call `id`, once it comes.
pub(super) fn later_answer(id: &str, limit: Duration) -> Value {
    let answer = wait_for(limit, || ANSWERS.with(|a| a.borrow_mut().remove(id)));
    answer.unwrap_or_else(|| panic!("no answer to {id}"))
}

pub(super) fn devtools_on(tab: &str, method: &str, params: Value) -> Value {
    ask("browser_pane_command", &[json!(tab), json!("devtools"), json!({"method": method, "params": params})])
}

/// Click into `/button` and type, as the Browser plugin does (`_focused`, `_click_ref`).
pub(super) fn click_and_type(tab: &str, text: &str) {
    let says = |want: &str| {
        let title = || with(|p| p.get(tab).map(|x| x.title.clone())).unwrap_or_default();
        assert!(wait_for(Duration::from_secs(10), || (title() == want).then_some(())).is_some(), "{} instead of {want}", title());
    };
    assert_eq!(devtools_on(tab, "Emulation.setFocusEmulationEnabled", json!({"enabled": true}))["ok"], json!(true));
    for (kind, button) in [("mouseMoved", "none"), ("mousePressed", "left"), ("mouseReleased", "left")] {
        let mouse = json!({"type": kind, "x": 100, "y": 100, "button": button, "clickCount": 1});
        assert_eq!(devtools_on(tab, "Input.dispatchMouseEvent", mouse)["ok"], json!(true));
    }
    says("DONE clicked");
    assert_eq!(devtools_on(tab, "Input.insertText", json!({"text": text}))["ok"], json!(true));
    says(&format!("DONE typed {text}"));
}

/// The test's own browser flags, after the product's.
pub(super) fn more_args() -> String {
    MORE_ARGS.with(|a| a.borrow().clone())
}

/// One test's PC: Ducky's data folder and the website, both gone when the test ends.
pub(super) struct Pc {
    pub(super) local: PathBuf,
    pub(super) site: Site,
}

impl Pc {
    pub(super) fn new() -> Pc {
        Pc::with_args(|_| String::new())
    }

    /// `more(port)`: browser flags for this test beside the product's.
    pub(super) fn with_args(more: impl FnOnce(u16) -> String) -> Pc {
        let local = std::env::temp_dir().join(format!("ducky-browser-live-{}-{}", std::process::id(), unique()));
        std::fs::create_dir_all(&local).unwrap();
        let site = Site::start();
        let more = more(site.port);
        Pc::on(local, site, &more)
    }

    fn on(local: PathBuf, site: Site, more: &str) -> Pc {
        // Everything below finds its folders from here: never this PC's own Ducky.
        std::env::set_var("LOCALAPPDATA", &local);
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let port = site.port;
        MORE_ARGS.set(format!(r#" --host-resolver-rules="MAP * 127.0.0.1:{port}, EXCLUDE 127.0.0.1, EXCLUDE localhost" {more}"#));
        let pc = Pc { local, site };
        pc.start();
        pc
    }

    pub(super) fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.site.port)
    }

    /// Ducky's window side, as after a start: nothing open yet, a window nobody sees, and the
    /// backend's word that nobody is signed in.
    pub(super) fn start(&self) {
        drop(UiHost::new(Vec::new()));
        let wake = create_msg_window().unwrap();
        let main = unsafe {
            CreateWindowExW(WS_EX_NOACTIVATE, w!("STATIC"), PCWSTR::null(), WS_POPUP, 0, 0, 1200, 800, None, None, None, None).unwrap()
        };
        ui(|u| (u.msg_hwnd, u.main) = (wake, Some(main)));
        account_is(LOCAL);
    }

    /// Open `path` of the website (or a whole address) in a page tab and wait for its answer:
    /// its title, once it says DONE. `logins`: the words of the Browser's setting.
    pub(super) fn page(&self, tab: &str, path: &str, logins: &str) -> String {
        self.open(tab, path, logins);
        self.answer(tab)
    }

    /// The same without waiting: a page that isn't expected to load.
    pub(super) fn open(&self, tab: &str, path: &str, logins: &str) {
        let url = if path.starts_with('/') { self.url(path) } else { path.to_string() };
        with(|p| p.get(tab).map(|x| x.title.clear()));
        let answer = open(tab, &url, "main", logins);
        assert_eq!(answer["ok"], json!(true), "{answer}");
        with(|p| p.get(tab).map(|x| x.take_focus = false)); // never this PC's focus
        set_bounds(tab, [0.0, 0.0, 1200.0, 800.0], [1200.0, 800.0], true, "", Vec::new());
    }

    /// The tab goes to the background, as when the person looks at another one.
    pub(super) fn hide(&self, tab: &str) {
        set_bounds(tab, [0.0; 4], [1200.0, 800.0], false, "hidden", Vec::new());
    }

    /// The next page's answer in a tab.
    pub(super) fn answer(&self, tab: &str) -> String {
        let title = wait_for(Duration::from_secs(60), || {
            let (title, failed) = with(|p| p.get(tab).map(|x| (x.title.clone(), x.failed.clone())))?;
            assert_eq!(failed, "", "{tab}");
            title.starts_with("DONE").then_some(title)
        });
        title.unwrap_or_else(|| panic!("no answer: {:?}, asked: {:?}", with(|p| p.get(tab).map(|x| x.state())), self.site.asked()))
    }

    /// Ducky closes as it does for the person, and the browser lets go of its folder. False: it
    /// never did.
    pub(super) fn quit(&self) -> bool {
        close_all()();
        self.gone()
    }

    /// Ducky ends after its window went, and the pages with it: what the window's X does.
    pub(super) fn quit_after_its_window(&self) {
        if let Some(main) = ui(|u| u.main.take()).flatten() {
            let _ = unsafe { DestroyWindow(main) };
        }
        assert!(self.quit(), "the browser never closed");
    }

    /// Ducky is killed: nothing is said, noted or locked. (Its pages do close, as they do when
    /// their program is gone.)
    pub(super) fn kill(&self) -> bool {
        let dead = with(std::mem::take);
        dead.list.into_iter().for_each(destroy);
        drop(dead.env);
        lock::killed();
        self.gone()
    }

    fn gone(&self) -> bool {
        for window in ui(|u| [u.main.take(), Some(std::mem::take(&mut u.msg_hwnd))]).into_iter().flatten().flatten() {
            let _ = unsafe { DestroyWindow(window) };
        }
        wait_for(Duration::from_secs(20), || (!folders(&self.local).iter().any(|f| browser_running(f))).then_some(())).is_some()
    }

    /// Quit Ducky and start it again.
    pub(super) fn restart(&self) {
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

/// Another program with the profile open, as the last Ducky while it still closes: this test
/// binary once more ([`live_other_ducky`]), signed in to the website until it is told to quit.
struct Other(std::process::Child);

const OTHER: &str = "DUCKY_LIVE_OTHER";

impl Other {
    fn holding(pc: &Pc) -> Other {
        use std::os::windows::process::CommandExt;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ui::panes::live::live_other_ducky", "--ignored", "--nocapture", "--test-threads=1"])
            .env(OTHER, pc.site.port.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.map_while(Result::ok).any(|line| line == "OPEN"), "the other Ducky never opened its page");
        Other(child)
    }

    fn quit(mut self) {
        drop(self.0.stdin.take());
        self.0.wait().unwrap();
    }
}

/// Does nothing unless [`Other`] started it.
#[test]
#[ignore = "starts a real WebView2"]
fn live_other_ducky() {
    let Some(port) = std::env::var(OTHER).ok().and_then(|p| p.parse().ok()) else { return };
    let pc = Pc::on(std::env::var_os("LOCALAPPDATA").unwrap().into(), Site { port, ..Site::default() }, "");
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    println!("\nOPEN");
    let (told, quit) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        let _ = told.send(());
    });
    wait_for(Duration::from_secs(60), || quit.try_recv().ok());
    close_all()();
    std::process::exit(0); // the folder is the first test's to remove
}

fn unique() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Every account's profile folder under this test's app data.
pub(super) fn folders(local: &Path) -> Vec<PathBuf> {
    let list = std::fs::read_dir(local.join("UEFN-Ducky").join("browser_logins"));
    list.into_iter().flatten().flatten().map(|e| e.path()).collect()
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_saved_login_survives_restart() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_private_beside_saved() {
    let pc = Pc::new();
    let private = "plugin:browser:browser~privatek3x9q::t1";
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(private, "/show", "keep"), LOST, "signed out beside the signed-in window");
    assert_eq!(pc.page(private, "/login", "keep"), "DONE signed in");
    close(private);
    assert_eq!(pc.page(private, "/show", "keep"), LOST, "closing the private window ends its session");
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_quit_lets_go_of_the_profile() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    let profile = profile_dir().unwrap();
    assert!(browser_running(&profile));
    close_all()(); // no window messages run any more, as at the end of `stop_backend`
    assert!(!browser_running(&profile));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_second_ducky_waits_for_the_first() {
    let pc = Pc::new();
    let first = Other::holding(&pc);
    assert_eq!(open(TAB, &pc.url("/show"), "main", "keep")["ok"], json!(true));
    let note = || with(|p| p.get(TAB).map(|x| x.note.clone())).filter(|note| !note.is_empty());
    assert_eq!(wait_for(Duration::from_secs(10), note).as_deref(), Some("Finishing your last session…"));
    first.quit();
    assert_eq!(pc.answer(TAB), KEPT, "signed in, as the first one left it");
    assert_eq!(note(), None);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_profile_that_stays_open_elsewhere_is_said() {
    let pc = Pc::new();
    let first = Other::holding(&pc);
    open(TAB, &pc.url("/show"), "main", "keep");
    let failed = || with(|p| p.get(TAB).map(|x| x.failed.clone())).filter(|failed| !failed.is_empty());
    assert!(wait_for(Duration::from_secs(30), failed).is_some_and(|why| why.starts_with("Another UEFN Ducky still has")));
    first.quit();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT, "opening the page again is enough");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_second_program_cannot_join() {
    let pc = Pc::new();
    let ducky = Other::holding(&pc);
    // The same folder and flags, and no word of wanting it alone: what a program would try that
    // wants the person's logins while Ducky is open.
    let options = webview2_com::CoreWebView2EnvironmentOptions::default();
    unsafe { options.set_additional_browser_arguments(format!("{}{}", environment::FLAGS, more_args())) };
    let (told, answer) = std::sync::mpsc::channel();
    let host = make_host(ui(|u| u.main).flatten().unwrap()).unwrap();
    let made = webview2_com::CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, env: Option<ICoreWebView2Environment>| {
            res?;
            let done = webview2_com::CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |res: windows::core::Result<()>, _: Option<ICoreWebView2Controller>| {
                    let _ = told.send(res.map_err(|e| e.code().0 as u32));
                    Ok(())
                },
            ));
            unsafe { env.unwrap().CreateCoreWebView2Controller(host, &done) }
        },
    ));
    let profile = HSTRING::from(pc.local.join("UEFN-Ducky").join("browser_logins").join(LOCAL).as_os_str());
    unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &profile, &ICoreWebView2EnvironmentOptions::from(options), &made) }.unwrap();
    let joined = wait_for(Duration::from_secs(30), || answer.try_recv().ok());
    assert!(matches!(joined, Some(Err(_))), "{joined:?}");
    ducky.quit();
}

/// The flags the running browser was started with.
fn browser_flags() -> Vec<String> {
    let mut id = 0;
    let page = with(|p| p.list.iter().find_map(|x| x.webview.clone())).unwrap();
    unsafe { page.BrowserProcessId(&mut id) }.unwrap();
    backend::proc::cmdline(i64::from(id)).0
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_browser_has_only_its_own_flags() {
    // Ducky's window's flags, and a port some program would like to control the Browser through.
    let around = format!("{} --remote-debugging-port=0", window::config::DEFAULT_ENV_BROWSER_ARGS);
    std::env::set_var(crate::BROWSER_ARGS_ENV, &around);
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let flags = browser_flags();
    let has = |flag: &str| flags.iter().any(|f| f.starts_with(flag));
    assert!(has("--force-webrtc-ip-handling-policy=default_public_interface_only"), "{flags:?}");
    for foreign in ["--remote-debugging", "--auto-select-desktop-capture-source"] {
        assert!(!has(foreign), "{foreign} in {flags:?}");
    }
    assert!(!flags.iter().any(|f| f.contains("WebRtcHideLocalIpsWithMdns")), "{flags:?}");
    assert!(!profile_dir().unwrap().join("EBWebView").join("DevToolsActivePort").exists());
    assert_eq!(std::env::var(crate::BROWSER_ARGS_ENV).as_deref(), Ok(around.as_str()), "the next window needs them again");
    std::env::remove_var(crate::BROWSER_ARGS_ENV);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_remote_debugging_never_gets_the_logins() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    std::env::set_var("UEFN_DUCKY_BROWSER_CDP", "1");
    pc.restart();
    let seen = pc.page(TAB, "/show", "keep");
    let port = profile_dir().unwrap().join("EBWebView").join("DevToolsActivePort").exists();
    std::env::remove_var("UEFN_DUCKY_BROWSER_CDP");
    assert_eq!((seen.as_str(), port), (LOST, true));
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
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
    let gone = || with(|p| p.list.is_empty()).then_some(());
    account_is(BOB);
    assert!(wait_for(Duration::from_secs(5), gone).is_some(), "Alice's page closed with her account");
    assert_eq!(pc.page(TAB, "/show", "keep"), LOST);
    account_is(ALICE);
    assert!(wait_for(Duration::from_secs(5), gone).is_some());
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_first_sign_in_keeps_logins() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
    with(|p| p.get(TAB).map(|x| x.title.clear()));
    account_is(ALICE);
    assert_eq!(pc.answer(TAB), KEPT, "the open page came back signed in");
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
    click_and_type(TAB, "duck");
    let shot = devtools_on(TAB, "Page.captureScreenshot", json!({"format": "png"}));
    assert!(shot["reply"]["data"].as_str().is_some_and(|png| png.len() > 1000), "{shot}");
}

/// How bright the middle of the page is, 0 to 255.
fn brightness(tab: &str) -> u8 {
    let shot = devtools_on(tab, "Page.captureScreenshot", json!({"format": "png"}));
    let file = base64::engine::general_purpose::STANDARD.decode(shot["reply"]["data"].as_str().unwrap()).unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(file)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    pixels[info.line_size * (info.height as usize / 2) + info.line_size / 2]
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_page_without_a_background_is_white() {
    let pc = Pc::new();
    // Until Dec 24 2026 its black text was on Ducky's own dark shade.
    pc.site.set("/bare", "", "<!doctype html><title>DONE bare</title><p>text");
    pc.site.set("/night", "", "<!doctype html><meta name=color-scheme content=dark><title>DONE night</title><p>text");
    assert_eq!(pc.page(TAB, "/bare", "keep"), "DONE bare");
    let turns = |light: bool| wait_for(Duration::from_secs(10), || ((brightness(TAB) > 200) == light).then_some(())).is_some();
    assert!(turns(true), "{}", brightness(TAB));
    assert_eq!(pc.page(TAB, "/night", "keep"), "DONE night");
    assert!(turns(false), "a page that is dark by itself stays dark: {}", brightness(TAB));
}

pub(super) fn refused_in(tab: &str) -> String {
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
    let told = pc.page(TAB, &page, "keep");
    let engine = shield::engine();
    assert!(!program.was_asked("/hit"), "the program was called: {told}, WebView2 {engine}");
    // An older engine doesn't check: there our blocker answers in the program's place, and to
    // the page any answer is one.
    if shield::checks_local(&engine) {
        assert_eq!((told.as_str(), refused_in(TAB).as_str()), ("DONE refused", "this PC and its network"), "WebView2 {engine}");
    }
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
    let folder = download_folder(&pc, TAB);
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

/// Where this test's pages save, never the person's Downloads. `tab`: one of each kind of logins.
pub(super) fn download_folder(pc: &Pc, tab: &str) -> PathBuf {
    let folder = pc.local.join("Downloads");
    std::fs::create_dir_all(&folder).unwrap();
    let page = with(|p| p.get(tab).and_then(|x| x.webview.clone())).unwrap();
    unsafe { page.cast::<ICoreWebView2_13>().unwrap().Profile().unwrap().SetDefaultDownloadFolderPath(&HSTRING::from(folder.as_os_str())) }.unwrap();
    folder
}

/// The Browser's list of files, as the page of `tab` gets it.
fn file_rows(tab: &str) -> Vec<Value> {
    downloads::command("", tab, Some(&json!({"do": "list"}))).unwrap()["downloads"].as_array().cloned().unwrap_or_default()
}

/// `/slow` is saved whole in `folder` under this name, and the list says so.
pub(super) fn slow_file_came(folder: &Path, name: &str) {
    let size = || std::fs::metadata(folder.join(name)).map_or(0, |m| m.len());
    let came = || file_rows(TAB).iter().any(|x| x["name"] == name && x["state"] == "done") && size() == 2 * SLOW_HALF as u64;
    let there = || std::fs::read_dir(folder).unwrap().flatten().map(|f| f.file_name()).collect::<Vec<_>>();
    assert!(wait_for(Duration::from_secs(20), || came().then_some(())).is_some(), "{name}: {:?} with {:?}", file_rows(TAB), there());
}

/// The launcher holds this many pages, with the ones that have no tab any more.
pub(super) fn pages_become(count: usize) {
    let open = || with(|p| p.list.iter().map(|x| x.id.clone()).collect::<Vec<_>>());
    assert!(wait_for(Duration::from_secs(10), || (open().len() == count).then_some(())).is_some(), "{:?}", open());
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_file_goes_on_when_its_tab_closes() {
    const OTHER: &str = "plugin:browser:browser::t2";
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let folder = download_folder(&pc, TAB);
    // Half-way, and at the very start, before the engine knows where the file goes.
    for (name, begun) in [("slow.txt", true), ("slow (1).txt", false)] {
        assert_eq!(pc.page(OTHER, "/", "keep"), "DONE");
        navigate(OTHER, &pc.url("/slow"));
        let runs = || file_rows(TAB).iter().any(|x| x["name"] == name && x["state"] == "running" && (!begun || x["bytes"] != 0));
        assert!(wait_for(Duration::from_secs(20), || runs().then_some(())).is_some(), "{:?}", file_rows(TAB));
        close(OTHER);
        assert_eq!(ask("browser_pane_list", &[])["pane_count"], json!(1), "nobody sees its page any more");
        slow_file_came(&folder, name);
        pages_become(1);
    }
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_private_windows_file_ends_with_it() {
    const SECRET: &str = "plugin:browser:browser~private1::t1";
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    assert_eq!(pc.page(SECRET, "/", "keep"), "DONE");
    let folder = download_folder(&pc, SECRET);
    navigate(SECRET, &pc.url("/slow"));
    assert!(wait_for(Duration::from_secs(20), || file_rows(SECRET).first().cloned()).is_some());
    close("plugin:browser:browser~private1");
    pages_become(1);
    assert_eq!(file_rows(SECRET), Vec::<Value>::new());
    wait_for(Duration::from_secs(8), || None::<()>); // longer than the site takes
    assert!(std::fs::metadata(folder.join("slow.txt")).map_or(0, |m| m.len()) < 2 * SLOW_HALF as u64);
}

/// What the browser's processes hold in RAM now.
fn browser_ram_mb() -> u64 {
    let env = with(|p| p.env.clone()).and_then(|e| e.cast::<ICoreWebView2Environment8>().ok()).unwrap();
    let (mut count, mut ids) = (0, Vec::new());
    unsafe {
        let list = env.GetProcessInfos().unwrap();
        list.Count(&mut count).unwrap();
        for i in 0..count {
            let mut id = 0;
            list.GetValueAtIndex(i).unwrap().ProcessId(&mut id).unwrap();
            ids.push(id.to_string());
        }
    }
    let ask = format!("(Get-Process -Id {} -ErrorAction SilentlyContinue | Measure-Object WorkingSet64 -Sum).Sum", ids.join(","));
    let out = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", &ask]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse::<u64>().unwrap() / 1_048_576
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_hidden_pages_give_their_memory_back() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/heavy", "keep"), "DONE");
    let shown = browser_ram_mb();
    pc.hide(TAB);
    let resting = || with(|p| p.get(TAB).is_some_and(|x| x.resting));
    assert!(wait_for(Duration::from_secs(10), || resting().then_some(())).is_some());
    let shrunk = wait_for(Duration::from_secs(20), || (browser_ram_mb() + 100 < shown).then_some(())).is_some();
    assert!(shrunk, "{shown} MB on screen, still {} MB off it", browser_ram_mb());
    // Back on screen: the same page, not loaded again.
    set_bounds(TAB, [0.0, 0.0, 1200.0, 800.0], [1200.0, 800.0], true, "", Vec::new());
    assert!(!resting());
    let kept = devtools_on(TAB, "Runtime.evaluate", json!({"expression": "keep.length + keep[7][9]", "returnByValue": true}));
    assert_eq!(kept["reply"]["result"]["value"], json!(207));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_pages_get_duckys_scrollbar_unless_they_have_one() {
    let pc = Pc::new();
    let page = |name: &str, more: &str| format!("<!doctype html><title>DONE {name}</title>{more}<body>{}", "<br>".repeat(300));
    // The first refuses every style of its own, as x.com does the ones put into it.
    pc.site.set("/strict", "Content-Security-Policy: style-src 'none'\r\n", &page("/strict", ""));
    pc.site.set("/styled", "", &page("/styled", "<style>::-webkit-scrollbar{width:20px}</style>"));
    let width = || {
        let call = json!({"expression": "innerWidth - document.documentElement.clientWidth", "returnByValue": true});
        devtools_on(TAB, "Runtime.evaluate", call)["reply"]["result"]["value"].clone()
    };
    for (path, wide) in [("/strict", 6), ("/styled", 20)] {
        assert_eq!(pc.page(TAB, path, "keep"), format!("DONE {path}"));
        assert!(wait_for(Duration::from_secs(10), || (width() == json!(wide)).then_some(())).is_some(), "{path}: {}", width());
    }
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_marker_only_on_this_pcs_own_pages() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/marker", "keep"), "DONE marker=true");
    assert_eq!(pc.page(TAB, "http://news.example/marker", "keep"), "DONE marker=undefined");
}
