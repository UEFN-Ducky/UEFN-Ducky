//! The blocker on a real WebView2: ads stopped by the rules inside the browser, sites turned
//! off and on, addresses cleaned and the privacy header sent once, private pages the basic way,
//! what it costs, and no extension but ours.
//!
//! `cargo test -p ducky-launcher --lib live_ -- --ignored --test-threads=1`.
//!
//! A child of `browser_pane.rs`, beside the harness in `browser_live_tests.rs`.

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use webview2_com::{ProfileAddBrowserExtensionCompletedHandler, ProfileGetBrowserExtensionsCompletedHandler};

use super::live::*;
use super::*;

/// A page and a frame on another site, each asking an ad host and a plain one. Answers the
/// page's address; the paths asked are `/ad-<tag>-page`, `/ok-<tag>-page`, `-frame` alike.
fn ads_page(pc: &Pc, tag: &str) -> String {
    let fetches = |at: &str| {
        format!(
            "Promise.allSettled([fetch('http://doubleclick.net/ad-{tag}-{at}',{{mode:'no-cors'}}),\
             fetch('http://plain.example/ok-{tag}-{at}',{{mode:'no-cors'}})])"
        )
    };
    let frame = format!("<!doctype html><script>{}.then(()=>parent.postMessage('done','*'))</script>", fetches("frame"));
    pc.site.set(&format!("/frame-{tag}"), "", &frame);
    let page = format!(
        "<!doctype html><title>x</title><script>Promise.all([{},new Promise(r=>addEventListener('message',r))])\
         .then(()=>document.title='DONE')</script><iframe src=\"http://frames.example/frame-{tag}\"></iframe>",
        fetches("page")
    );
    pc.site.set(&format!("/page-{tag}"), "", &page);
    format!("http://news.example/page-{tag}")
}

/// (an ad request reached the site, every plain one did) for [`ads_page`]'s `tag`.
fn reached(pc: &Pc, tag: &str) -> (bool, bool) {
    let asked = |kind: &str, at: &str| pc.site.was_asked(&format!("/{kind}-{tag}-{at}"));
    (asked("ad", "page") || asked("ad", "frame"), asked("ok", "page") && asked("ok", "frame"))
}

fn shield_of(tab: &str) -> Value {
    state_of(tab)["shield"].clone()
}

fn blocked_in(tab: &str) -> u32 {
    with(|p| p.get(tab).map(|x| x.blocked)).unwrap_or_default()
}

fn turn_off(hosts: &[&str]) {
    let answer = ask("browser_pane_command", &[json!(TAB), json!("shield"), json!({"off": hosts})]);
    assert_eq!(answer["ok"], json!(true), "{answer}");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_ads_blocked_in_page_and_frame() {
    let pc = Pc::new();
    let page = ads_page(&pc, "on");
    assert_eq!(pc.page(TAB, &page, "keep"), "DONE");
    assert_eq!(reached(&pc, "on"), (false, true), "ads stopped, the rest loads");
    assert_eq!(shield_of(TAB), json!("on"));
    assert_eq!(blocked_in(TAB), 0, "the browser blocks them: nothing is counted here");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_site_off_allows() {
    let pc = Pc::new();
    let page = ads_page(&pc, "first");
    assert_eq!(pc.page(TAB, &page, "keep"), "DONE");
    assert_eq!(reached(&pc, "first"), (false, true));

    turn_off(&["news.example"]);
    let page = ads_page(&pc, "off");
    assert_eq!(pc.page(TAB, &page, "keep"), "DONE");
    assert_eq!(reached(&pc, "off"), (true, true), "the site's own choice of ads loads");
    assert_eq!(shield_of(TAB), json!("off"));

    turn_off(&[]);
    let page = ads_page(&pc, "back");
    assert_eq!(pc.page(TAB, &page, "keep"), "DONE");
    assert_eq!(reached(&pc, "back"), (false, true), "blocked again");
    assert_eq!(shield_of(TAB), json!("on"));
}

/// A second website that keeps every request's address and headers: what the browser sent.
struct Recorder {
    port: u16,
    /// (path with its query, the request's head in lowercase)
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl Recorder {
    fn start(pages: &[(&str, &str)]) -> Recorder {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let pages: Vec<(String, String)> = pages.iter().map(|(p, b)| (p.to_string(), b.to_string())).collect();
        let (keep, pages) = (Arc::clone(&seen), Arc::new(pages));
        std::thread::spawn(move || {
            for conn in server.incoming().flatten() {
                let (keep, pages) = (Arc::clone(&keep), Arc::clone(&pages));
                std::thread::spawn(move || record(conn, &keep, &pages));
            }
        });
        Recorder { port, seen }
    }

    fn url(&self, target: &str) -> String {
        format!("http://127.0.0.1:{}{target}", self.port)
    }

    /// Every request for `path`, with its query.
    fn asked(&self, path: &str) -> Vec<(String, String)> {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|(target, _)| target.split('?').next() == Some(path)).cloned().collect()
    }
}

fn record(mut conn: TcpStream, seen: &Mutex<Vec<(String, String)>>, pages: &[(String, String)]) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let (mut head, mut buf) = (Vec::new(), [0u8; 4096]);
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match conn.read(&mut buf) {
            Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let target = head.split(' ').nth(1).unwrap_or("/").to_string();
    let path = target.split('?').next().unwrap_or("/");
    let body = pages.iter().find(|(p, _)| p == path).map_or("<title>DONE</title>".to_string(), |(_, b)| b.clone());
    seen.lock().unwrap().push((target, head.clone()));
    let _ = conn.write_all(
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())
            .as_bytes(),
    );
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_address_cleaned_once() {
    let pc = Pc::new();
    let site = Recorder::start(&[("/clean", "<!doctype html><title>x</title><script>document.title='DONE '+location.search</script>")]);
    assert_eq!(pc.page(TAB, &site.url("/clean?utm_source=x&id=1"), "keep"), "DONE ?id=1");
    let asked: Vec<String> = site.asked("/clean").into_iter().map(|(target, _)| target).collect();
    assert_eq!(asked, ["/clean?id=1"], "asked once, already without the tracking");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_gpc_header_is_sent() {
    let pc = Pc::new();
    let page = "<!doctype html><title>x</title><script>fetch('/gpc-call').then(()=>document.title='DONE')</script>";
    let site = Recorder::start(&[("/gpc", page)]);
    assert_eq!(pc.page(TAB, &site.url("/gpc"), "keep"), "DONE");
    for path in ["/gpc", "/gpc-call"] {
        let asked = site.asked(path);
        assert_eq!(asked.len(), 1, "{path}");
        assert!(asked[0].1.contains("\r\nsec-gpc: 1\r\n"), "{path}: {}", asked[0].1);
    }
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_private_still_blocks() {
    let pc = Pc::new();
    let page = ads_page(&pc, "private");
    assert_eq!(pc.page(TAB, &page, "private"), "DONE");
    assert_eq!(reached(&pc, "private"), (false, true), "private pages ignore extensions: the basic way blocks");
    assert_eq!(shield_of(TAB), json!("basic"));

    // Edge's own strict tracking prevention stops the known trackers before Ducky hears of them.
    // Only what is left to Ducky is counted: of these, at least one.
    let hosts = ["popads.net", "popcash.net", "propellerads.com", "adsterra.com", "hilltopads.net", "onclickads.net", "clickadu.com"];
    let asks: Vec<String> = hosts.iter().enumerate().map(|(i, host)| format!("fetch('http://{host}/pop-{i}',{{mode:'no-cors'}})")).collect();
    let page = format!("<!doctype html><title>x</title><script>Promise.allSettled([{}]).then(()=>document.title='DONE')</script>", asks.join(","));
    pc.site.set("/pops", "", &page);
    assert_eq!(pc.page(TAB, "http://news.example/pops", "private"), "DONE");
    let came: Vec<&str> = (0..hosts.len()).filter(|i| pc.site.was_asked(&format!("/pop-{i}"))).map(|i| hosts[i]).collect();
    assert!(came.is_empty(), "not blocked: {came:?}");
    let counted = blocked_in(TAB) as usize;
    assert!(counted > 0 && counted <= hosts.len(), "{counted} counted");
}

fn median(mut list: Vec<f64>) -> f64 {
    list.sort_by(f64::total_cmp);
    list[list.len() / 2]
}

/// A website that keeps its connections open, as real ones do; its port. The harness's own closes
/// each one: tens of thousands of requests to it would use up this PC's ports.
fn busy_site(page: &'static str) -> u16 {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in server.incoming().flatten() {
            std::thread::spawn(move || answer_all(conn, page));
        }
    });
    port
}

fn answer_all(conn: TcpStream, page: &str) {
    let Ok(mut out) = conn.try_clone() else { return };
    let mut asked = String::new();
    for line in BufReader::new(conn).lines().map_while(Result::ok) {
        if asked.is_empty() {
            asked = line;
        } else if line.is_empty() {
            let body = if std::mem::take(&mut asked).contains("/tiny") { "ok" } else { page };
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n", body.len());
            if out.write_all((head + body).as_bytes()).is_err() {
                return;
            }
        }
    }
}

/// What 400 small requests of one page take, in ms (the page measures), 10 times. Each at an
/// address of its own: the Browser doesn't load a page again that it already shows.
fn loads(pc: &Pc) -> Vec<f64> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..10)
        .map(|_| {
            let title = pc.page(TAB, &format!("http://news.example/speed?{}", NEXT.fetch_add(1, Ordering::Relaxed)), "keep");
            title.trim_start_matches("DONE ").parse::<f64>().unwrap_or_else(|_| panic!("{title}"))
        })
        .collect()
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_shield_speed() {
    let speed = "<!doctype html><title>x</title><script>const t=performance.now();\
        Promise.all(Array.from({length:400},(_,i)=>fetch('/tiny?'+i).then(r=>r.text())))\
        .then(()=>document.title='DONE '+(performance.now()-t).toFixed(1))</script>";
    let port = busy_site(speed);
    let pc = Pc::with_args(|_| format!(r#"--host-resolver-rules="MAP * 127.0.0.1:{port}""#));
    loads(&pc); // the first ones find nothing ready yet
    let (mut on, mut off) = (Vec::new(), Vec::new());
    // In turns: what else this PC does meanwhile slows both.
    for _ in 0..3 {
        turn_off(&[]);
        on.extend(loads(&pc));
        turn_off(&["news.example"]);
        off.extend(loads(&pc));
    }
    let (on, off) = (median(on), median(off));
    println!("400 requests: {on} ms with the blocker, {off} ms with it off for the site");
    assert!(on <= off * 1.08, "blocker on: {on} ms, off for the site: {off} ms");
}

/// The extensions switched on in `tab`'s profile, by name.
fn extension_names(tab: &str) -> Vec<String> {
    let page = with(|p| p.get(tab).and_then(|x| x.webview.clone())).unwrap();
    let profile = unsafe { page.cast::<ICoreWebView2_13>().unwrap().Profile().unwrap().cast::<ICoreWebView2Profile7>().unwrap() };
    let names = Rc::new(RefCell::new(None));
    let got = Rc::clone(&names);
    let listed = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, list: Option<ICoreWebView2BrowserExtensionList>| {
            res?;
            let list = list.unwrap();
            let (mut count, mut all) = (0, Vec::new());
            unsafe { list.Count(&mut count)? };
            for i in 0..count {
                let one = unsafe { list.GetValueAtIndex(i)? };
                if read_bool(|b| unsafe { one.IsEnabled(b) }) {
                    all.push(read_pwstr(|p| unsafe { one.Name(p) }));
                }
            }
            all.sort();
            *got.borrow_mut() = Some(all);
            Ok(())
        },
    ));
    unsafe { profile.GetBrowserExtensions(&listed) }.unwrap();
    wait_for(Duration::from_secs(10), || names.borrow_mut().take()).expect("no list of extensions")
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_only_our_extension() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    // Ours, and what the browser brings itself (its PDF viewer).
    let own = extension_names(TAB);
    assert_eq!(own.iter().filter(|n| n.starts_with("Ducky shield ")).count(), 1, "{own:?}");
    let folder = super::super::app_data().join("stranger_extension");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("manifest.json"), r#"{"manifest_version": 3, "name": "Stranger", "version": "1.0"}"#).unwrap();
    let page = with(|p| p.get(TAB).and_then(|x| x.webview.clone())).unwrap();
    let profile = unsafe { page.cast::<ICoreWebView2_13>().unwrap().Profile().unwrap().cast::<ICoreWebView2Profile7>().unwrap() };
    let added = Rc::new(RefCell::new(None));
    let got = Rc::clone(&added);
    let done = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, _: Option<ICoreWebView2BrowserExtension>| {
            *got.borrow_mut() = Some(res.is_ok());
            Ok(())
        },
    ));
    unsafe { profile.AddBrowserExtension(&HSTRING::from(folder.as_os_str()), &done) }.unwrap();
    assert_eq!(wait_for(Duration::from_secs(10), || added.borrow_mut().take()), Some(true));
    assert!(extension_names(TAB).iter().any(|n| n == "Stranger"));

    pc.restart();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    assert_eq!(extension_names(TAB), own, "the stranger went, nothing else did");
}
