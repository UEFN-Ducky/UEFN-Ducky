//! The web tools' hidden pages on a real WebView2: one that fills itself, redirects, the limit, a
//! check for people, and whose logins they have.
//!
//! `cargo test -p ducky-launcher --lib live_reader -- --ignored --test-threads=1`.
//!
//! A child of `browser_pane.rs`, beside the harness in `browser_live_tests.rs`.

use std::time::Duration;

use serde_json::{json, Value};

use super::live::*;
use super::reader::pages;
use super::{call, profiles, reader, with};

/// Fills itself a second after it loaded, as an app of scripts does.
const LATE: &str = "<!doctype html><title>x</title><body><script>setTimeout(()=>{document.title='Late';\
document.body.innerHTML='<h1>The duck</h1><p>'+'It swims. '.repeat(60)+'</p>'},1000)</script>";
/// Tries everything a page nobody sees must not do.
const NOISY: &str = "<!doctype html><title>Noisy</title><body><p id=p></p><script>window.open('/popup');alert('x');\
navigator.geolocation.getCurrentPosition(()=>0,()=>0);const a=document.createElement('a');a.href='/file';a.download='x';a.click();\
p.textContent='It swims. '.repeat(60)</script>";
const CHECK: &str = "<!doctype html><title>Just a moment...</title><body><p>One moment</p><script>if(!'COOKIES'.includes('human=1'))\
window._cf_chl_opt={};else document.body.innerHTML='<h1>Welcome</h1><p>'+'It swims. '.repeat(60)+'</p>'</script>";

fn begin(url: &str, wait_ms: u64) -> String {
    let id = format!("reader-{url}-{:?}", std::time::Instant::now());
    assert!(call(&id, "browser_pane_command", &[json!(""), json!("read"), json!({"url": url, "wait_ms": wait_ms})]));
    id
}

fn read(url: &str) -> Value {
    later_answer(&begin(url, 15_000), Duration::from_secs(40))
}

fn listed() -> Value {
    ask("browser_pane_list", &[])["pane_count"].clone()
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_reader_reads_a_page_that_fills_itself_and_closes() {
    let pc = Pc::new();
    pc.site.set("/late", "", LATE);
    let page = read("http://news.example/late");
    assert_eq!((&page["ok"], &page["title"]), (&json!(true), &json!("Late")), "{page}");
    assert!(page["text"].as_str().unwrap().contains("It swims.") && page["html"].as_str().unwrap().contains("<h1>The duck</h1>"));
    assert_eq!(page["url"], json!("http://news.example/late"));
    assert_eq!(listed(), json!(0), "no tab of the person's");
    assert!(with(|p| p.list.iter().all(|x| !x.shown())), "nothing on the screen");
    // Used again, then gone.
    assert_eq!(read("http://news.example/late")["ok"], json!(true));
    assert_eq!(pages(), 1);
    assert!(wait_for(Duration::from_secs(10), || (pages() == 0 && with(|p| p.list.is_empty())).then_some(())).is_some(), "it never closed");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_reader_has_no_login_of_the_person() {
    let pc = Pc::new();
    pc.site.set("/who", "", &format!("<title>Who</title><p>cookies: COOKIES.</p><p>{}</p>", "It swims. ".repeat(60)));
    assert_eq!(pc.page(TAB, "http://news.example/login", "keep"), "DONE signed in");
    let page = read("http://news.example/who");
    assert!(page["text"].as_str().unwrap().contains("cookies: ."), "{page}");
    let whose = with(|p| p.list.iter().filter(|x| reader::is_reader(&x.id)).map(|x| (x.profile.clone(), x.private)).collect::<Vec<_>>());
    assert_eq!(whose, [(profiles::DUCKS.to_string(), false)]);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_reader_checks_every_address_also_after_a_redirect() {
    let pc = Pc::new();
    pc.site.set("/go", "", "<script>location.href='http://router.example/admin'</script>");
    pc.site.set("/moved", "Location: http://router.example/admin\r\n", "");
    for url in ["http://router.example/admin", "http://news.example/go", "http://news.example/moved"] {
        let page = read(url);
        assert_eq!((&page["ok"], &page["error"]), (&json!(false), &json!("blocked address")), "{page}");
    }
    assert!(!pc.site.was_asked("/admin"), "{:?}", pc.site.asked());
    pc.site.set("/new", "Location: http://other.example/late\r\n", "");
    pc.site.set("/late", "", LATE);
    let page = read("http://news.example/new");
    assert_eq!((&page["ok"], &page["url"]), (&json!(true), &json!("http://other.example/late")), "{page}");
    assert_eq!(read("file:///C:/Windows/win.ini")["error"], json!("unsupported address"));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_reader_opens_no_window_file_or_question() {
    let pc = Pc::new();
    pc.site.set("/noisy", "", NOISY);
    let page = read("http://news.example/noisy");
    assert_eq!(page["title"], json!("Noisy"), "{page}");
    assert!(questions().is_empty());
    assert_eq!(listed(), json!(0));
    assert!(!pc.site.was_asked("/popup"));
    assert_eq!(read("http://news.example/file")["error"], json!("it is a file, not a page"));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_reader_reads_three_at_once_and_no_more() {
    let pc = Pc::new();
    pc.site.set("/late", "", LATE);
    let calls: Vec<String> = (0..4).map(|n| begin(&format!("http://s{n}.example/late"), 20_000)).collect();
    let answers: Vec<Value> = calls.iter().map(|id| later_answer(id, Duration::from_secs(40))).collect();
    assert!(answers[..3].iter().all(|a| a["ok"] == json!(true)), "{answers:?}");
    assert_eq!(answers[3]["error"], json!("the browser is busy with other pages"));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_reader_gives_a_check_to_the_person_and_reads_on_after_it() {
    let pc = Pc::new();
    pc.site.set("/check", "", CHECK);
    pc.site.set("/click", "Set-Cookie: human=1; Max-Age=600; Path=/\r\n", "<title>DONE clicked</title>");
    let page = read("http://shop.example/check");
    assert_eq!((&page["closed"], &page["url"]), (&json!("human_check"), &json!("http://shop.example/check")), "{page}");
    // The person answers it in the duckies' Browser window, also when they keep no logins.
    let window = format!("{}::c1", profiles::DUCKS_WINDOW);
    assert_eq!(pc.page(&window, "http://shop.example/click", "private"), "DONE clicked");
    let page = read("http://shop.example/check");
    assert_eq!(page["ok"], json!(true), "{page}");
    assert!(page["text"].as_str().unwrap().contains("Welcome"));
}
