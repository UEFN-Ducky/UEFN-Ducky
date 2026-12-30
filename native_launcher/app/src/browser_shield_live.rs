//! The blocker on a real WebView2: ads stopped by the rules inside the browser and the boxes they
//! leave hidden, sites turned off and on, addresses cleaned and the privacy header sent once,
//! private pages the basic way, what it costs, and no extension but ours.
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
/// page's address; the paths asked are `/ad-<tag>-page`, `/ok-<tag>-page`, `-frame` alike. Until
/// it says DONE the title lists what is over: a page that hangs says where.
fn ads_page(pc: &Pc, tag: &str) -> String {
    let fetches = |at: &str| {
        let ask = |host: &str, kind: &str| {
            format!("fetch('http://{host}/{kind}-{tag}-{at}',{{mode:'no-cors'}}).catch(()=>0).then(()=>got('{kind}-{at}'))")
        };
        format!("Promise.all([{},{}])", ask("doubleclick.net", "ad"), ask("plain.example", "ok"))
    };
    let frame = format!(
        "<!doctype html><script>const got=what=>parent.postMessage(what,'*');got('frame');{}.then(()=>got('done'))</script>",
        fetches("frame")
    );
    pc.site.set(&format!("/frame-{tag}"), "", &frame);
    let page = format!(
        "<!doctype html><title>x</title><script>const got=what=>{{document.title+=' '+what}};\
         Promise.all([{},new Promise(r=>addEventListener('message',e=>e.data==='done'?r():got(e.data)))])\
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

/// A page of an added profile.
const WORK: &str = "plugin:browser:browser~uwork1abc9de::t1";

#[test]
#[ignore = "starts a real WebView2"]
fn live_every_profile_blocks_and_the_button_counts_in_all() {
    let pc = Pc::new();
    let both = |when: &str, ads: bool, says: &str| {
        for (tab, whose) in [(TAB, "main"), (WORK, "work")] {
            let tag = format!("{when}-{whose}");
            assert_eq!(pc.page(tab, &ads_page(&pc, &tag), "keep"), "DONE", "{tag}");
            assert_eq!(reached(&pc, &tag), (ads, true), "{tag}");
            assert_eq!(shield_of(tab), json!(says), "{tag}");
        }
    };
    both("on", false, "on");
    turn_off(&["news.example"]);
    both("off", true, "off");
    turn_off(&[]);
    both("back", false, "on");
    // Changed while Work has no page: its next one brings the list in.
    close(WORK);
    turn_off(&["news.example"]);
    both("later", true, "off");
}

const PRIVATE: &str = "plugin:browser:browser::t2";
/// A page with this header allows no style at all.
const NO_STYLES: &str = "Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'\r\n";

/// A page whose title says which of its elements (by id) show.
fn boxes_page(pc: &Pc, path: &str, headers: &str) {
    let page = "<!doctype html><title>x</title><body><div id=\"everywhere\" class=\"ad-space\">ad</div>\
        <div id=\"here\" class=\"hello-bar\">ad</div><div id=\"words\">words</div><script>addEventListener('load',()=>setTimeout(()=>{\
        const shows=[...document.querySelectorAll('div')].filter(e=>getComputedStyle(e).display!=='none').map(e=>e.id);\
        document.title='DONE '+shows.join(' ')},300))</script>";
    pc.site.set(path, headers, page);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_ad_boxes_are_hidden() {
    let pc = Pc::new();
    for path in ["/boxes", "/boxes-off", "/boxes-back"] {
        boxes_page(&pc, path, NO_STYLES);
    }
    assert_eq!(pc.page(TAB, "http://news.example/boxes", "keep"), "DONE here words", "what goes on every site");
    // `247wallst.com##.hello-bar` in EasyList: when it is gone there, take another from hide.js.
    assert_eq!(pc.page(TAB, "http://247wallst.com/boxes", "keep"), "DONE words", "and what goes on one");
    let all = "DONE everywhere here words";
    assert_eq!(pc.page(TAB, "/boxes", "keep"), all, "this PC's own page");
    turn_off(&["247wallst.com"]);
    assert_eq!(pc.page(TAB, "http://www.247wallst.com/boxes-off", "keep"), all, "the blocker is off there");
    boxes_page(&pc, "/private-off", "");
    assert_eq!(pc.page(PRIVATE, "http://247wallst.com/private-off", "private"), all);
    turn_off(&[]);
    assert_eq!(pc.page(TAB, "http://www.247wallst.com/boxes-back", "keep"), "DONE words");
    // Private pages have a script for it. A site's own boxes go where the page allows styles.
    boxes_page(&pc, "/private", "");
    assert_eq!(pc.page(PRIVATE, "http://247wallst.com/private", "private"), "DONE words");
    assert_eq!(pc.page(PRIVATE, "http://news.example/boxes", "private"), "DONE here words");
    assert_eq!(pc.page(PRIVATE, "/private", "private"), all, "this PC's own page");
}

/// A page that asks for each of `addresses` as a script, then says DONE.
fn scripts_page(pc: &Pc, path: &str, addresses: &[String]) {
    let list = serde_json::to_string(addresses).unwrap();
    let page = format!(
        "<!doctype html><title>x</title><script>Promise.all({list}.map(src=>new Promise(r=>{{const s=document.createElement('script');\
         s.src=src;s.onload=s.onerror=r;document.head.append(s)}}))).then(()=>document.title='DONE')</script>"
    );
    pc.site.set(path, "", &page);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_rules_for_files_own_pages_and_this_pc() {
    let pc = Pc::new();
    for (tab, kind) in [(TAB, "keep"), (PRIVATE, "private")] {
        let ask = |page: &str, tag: &str| {
            let list = [format!("http://plain.example/{tag}/pagead.js"), format!("http://api.hotjar.com/{tag}/a.js"), format!("http://plain.example/{tag}/a.js")];
            scripts_page(&pc, "/kinds", &list);
            assert_eq!(pc.page(tab, page, kind), "DONE", "{page} opens");
            ["pagead.js", "a.js"].map(|file| {
                let came = |host: &str| pc.site.asked().contains(&format!("{host} /{tag}/{file}"));
                (came("plain.example"), came("api.hotjar.com"))
            })
        };
        // One file of a site, and a service on a page that isn't its own.
        assert_eq!(ask("http://news.example/kinds", &format!("{kind}-news")), [(false, false), (true, false)], "{kind}");
        assert_eq!(ask("http://app.hotjar.com/kinds", &format!("{kind}-own")), [(false, false), (true, true)], "{kind}");
        // The person's own work on this PC: nothing of it is an ad.
        let own = [pc.url(&format!("/{kind}/pagead.js")), pc.url(&format!("/{kind}/widget/ads.js")).replace("127.0.0.1", "localhost")];
        scripts_page(&pc, "/kinds", &own);
        assert_eq!(pc.page(tab, "/kinds", kind), "DONE");
        assert!(["pagead.js", "widget/ads.js"].iter().all(|file| pc.site.was_asked(&format!("/{kind}/{file}"))), "{kind}: {:?}", pc.site.asked());
    }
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

#[test]
#[ignore = "starts a real WebView2"]
fn live_private_knows_the_big_lists() {
    let pc = Pc::new();
    // The first site of each rule that is about whole sites and nothing else.
    let first = |rule: &'static str| {
        let (sites, rest) = rule.split_once("{\"requestDomains\":[\"")?.1.split_once("\"]")?;
        sites.split('"').next().filter(|_| rest.starts_with('}'))
    };
    let hosts: Vec<&str> = include_str!("browser_shield/rules.json").lines().filter_map(first).take(15).collect();
    let asks: Vec<String> = hosts.iter().enumerate().map(|(i, host)| format!("fetch('http://{host}/big-{i}',{{mode:'no-cors'}})")).collect();
    let failed = "then(all=>document.title='DONE '+all.filter(x=>x.status==='rejected').length)";
    pc.site.set("/big", "", &format!("<!doctype html><title>x</title><script>Promise.allSettled([{}]).{failed}</script>", asks.join(",")));
    assert_eq!(pc.page(TAB, "http://news.example/big", "private"), format!("DONE {}", hosts.len()), "to the page they fail");
    let came: Vec<&str> = (0..hosts.len()).filter(|i| pc.site.was_asked(&format!("/big-{i}"))).map(|i| hosts[i]).collect();
    assert!(hosts.len() > 10 && came.is_empty(), "of {hosts:?} not blocked: {came:?}");
    assert!(blocked_in(TAB) as usize > hosts.len() / 2, "{} counted", blocked_in(TAB));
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

/// What the page measures, in ms, 10 times. Each at an address of its own: the Browser doesn't load
/// a page again that it already shows.
fn loads(pc: &Pc) -> Vec<f64> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..10)
        .map(|_| {
            let title = pc.page(TAB, &format!("http://news.example/speed?{}", NEXT.fetch_add(1, Ordering::Relaxed)), "keep");
            title.trim_start_matches("DONE ").parse::<f64>().unwrap_or_else(|_| panic!("{title}"))
        })
        .collect()
}

/// The median of [`loads`] of `page` with the blocker on and with it off for the site, and of what a
/// click on the shield takes until its rules are in.
fn on_and_off(page: &'static str) -> (f64, f64, f64) {
    let port = busy_site(page);
    let pc = Pc::with_args(|_| format!(r#"--host-resolver-rules="MAP * 127.0.0.1:{port}""#));
    loads(&pc); // the first ones find nothing ready yet
    let (mut on, mut off, mut clicks) = (Vec::new(), Vec::new(), Vec::new());
    let mut click = |hosts: &[&str]| {
        let start = Instant::now();
        turn_off(hosts);
        clicks.push(start.elapsed().as_secs_f64() * 1000.0);
    };
    // In turns: what else this PC does meanwhile slows both.
    for _ in 0..3 {
        click(&[]);
        on.extend(loads(&pc));
        click(&["news.example"]);
        off.extend(loads(&pc));
    }
    (median(on), median(off), median(clicks))
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_shield_speed() {
    let (on, off, click) = on_and_off(
        "<!doctype html><title>x</title><script>const t=performance.now();\
         Promise.all(Array.from({length:400},(_,i)=>fetch('/tiny?'+i).then(r=>r.text())))\
         .then(()=>document.title='DONE '+(performance.now()-t).toFixed(1))</script>",
    );
    println!("400 requests: {on} ms with the blocker, {off} ms with it off for the site; a click on the shield: {click:.0} ms");
    assert!(on <= off * 1.08, "blocker on: {on} ms, off for the site: {off} ms");
    // The Browser's window loads the page again after 2 s at the latest (SHIELD_WAIT_MS in its shield.js).
    assert!(click < 2000.0, "a click on the shield: {click} ms");
}

/// From the first byte to the end of the load, for a page of 6000 elements with 200 class names.
#[test]
#[ignore = "starts a real WebView2"]
fn live_hiding_speed() {
    let (on, off, _) = on_and_off(
        "<!doctype html><title>x</title><body><script>let h='';for(let i=0;i<6000;i++)h+=`<div class=\"c${i%200} item\"><a href=\"/x${i}\">${i}</a></div>`;\
         document.body.insertAdjacentHTML('beforeend',h);document.body.offsetHeight;\
         addEventListener('load',()=>setTimeout(()=>{const n=performance.getEntriesByType('navigation')[0];\
         document.title='DONE '+(n.loadEventEnd-n.responseStart).toFixed(1)}))</script>",
    );
    println!("a page of 6000 elements: {on} ms with the blocker, {off} ms with it off for the site");
    assert!(on <= off * 1.5 + 60.0, "blocker on: {on} ms, off for the site: {off} ms");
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
