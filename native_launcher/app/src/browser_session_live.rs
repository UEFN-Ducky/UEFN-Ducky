//! Cookies without an end date on a real WebView2: signed in, Ducky closes or is killed, and
//! the site still knows the person; never on payment pages, never when the person chose
//! `lasting`, and every cookie comes back as it was set.
//!
//! `cargo test -p ducky-launcher --lib live_session -- --ignored --test-threads=1`.

use std::time::Duration;

use serde_json::{json, Value};

use super::environment::profile_dir;
use super::live::*;
use super::{close, session, with};

/// A page of an added profile.
const WORK: &str = "plugin:browser:browser~uwork1abc9de::t1";

/// The lasting cookie is back, the one without an end date is not.
const LASTING_ONLY: &str = "DONE cookie=kept session=lost storage=kept database=kept";

/// Session cookies are only noted a moment after a page changed them: wait for the file.
fn noted() -> std::path::PathBuf {
    let file = profile_dir().unwrap().join(session::FILE);
    assert!(wait_for(Duration::from_secs(20), || file.is_file().then_some(())).is_some(), "the session cookies were never noted");
    file
}

/// Let every timer of the pages run once more.
fn settle() {
    let _ = wait_for(Duration::from_secs(2), || None::<()>);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_session_cookies_survive_a_restart() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}

/// Alice signs in to the main profile, Bob to the other one, on the same site.
fn two_people(pc: &Pc) {
    for (tab, name) in [(TAB, "alice"), (WORK, "bob")] {
        let path = format!("/in-{name}");
        pc.site.set(&path, &format!("Set-Cookie: who={name}; HttpOnly; Path=/\r\n"), "<title>DONE in</title>");
        assert_eq!(pc.page(tab, &path, "keep"), "DONE in");
    }
    for path in ["/who", "/who-again"] {
        pc.site.set(path, "", "<title>DONE COOKIES</title>");
    }
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_session_cookies_of_two_profiles_survive_a_restart() {
    let pc = Pc::new();
    two_people(&pc);
    pc.restart();
    assert_eq!(pc.page(WORK, "/who", "keep"), "DONE who=bob");
    assert_eq!(pc.page(TAB, "/who", "keep"), "DONE who=alice");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_session_cookies_survive_their_profile_closing() {
    let pc = Pc::new();
    two_people(&pc);
    close(WORK);
    assert!(wait_for(Duration::from_secs(10), || with(|p| p.leaving.is_empty()).then_some(())).is_some(), "it never closed");
    settle();
    assert_eq!(pc.page(TAB, "/who", "keep"), "DONE who=alice");
    assert_eq!(pc.page(WORK, "/who-again", "keep"), "DONE who=bob", "the browser never ended");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_clearing_one_profile_leaves_the_other_signed_in() {
    let pc = Pc::new();
    two_people(&pc);
    person_presses(true);
    questions();
    let cleared = ask("browser_clear_browsing_data", &[json!("cookies"), json!("work1a")]);
    assert_eq!(cleared["ok"], json!(true), "{cleared}");
    assert_eq!(questions(), ["Sign out of every website in this Browser profile?"]);
    settle();
    pc.restart();
    assert_eq!(pc.page(WORK, "/who", "keep").trim_end(), "DONE");
    assert_eq!(pc.page(TAB, "/who", "keep"), "DONE who=alice");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_session_cookies_survive_a_killed_ducky() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    noted();
    pc.kill();
    pc.start();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}

/// Ducky closed by its window's X a moment after the sign-in, before the timer noted anything: the
/// pages go with the window. Until Dec 23 2026 they were asked only after that, and the sign-in was
/// lost.
#[test]
#[ignore = "starts a real WebView2"]
fn live_a_sign_in_just_before_the_window_closes_is_kept() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    settle();
    pc.site.set("/late", "Set-Cookie: sess=1; HttpOnly; Path=/\r\n", "<title>DONE late</title>");
    assert_eq!(pc.page(TAB, "/late", "keep"), "DONE late");
    super::window_closes();
    pc.quit_after_its_window();
    pc.start();
    assert_eq!(pc.page(TAB, "/show", "keep"), "DONE cookie=lost session=kept storage=lost database=lost");
}

/// Until the review of Dec 23 2026 a start of Ducky without opening the Browser, or a change of
/// account in it, deleted what was noted.
#[test]
#[ignore = "starts a real WebView2"]
fn live_a_start_without_the_browser_keeps_the_session_cookies() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    pc.restart();
    pc.restart();
    super::account_is(BOB);
    super::account_is(backend::store::account::LOCAL);
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_no_session_cookies_of_payment_pages() {
    let pc = Pc::new();
    // A bank the browser doesn't force onto https (most are), which the test's website can't speak.
    assert_eq!(pc.page(TAB, "http://td.com/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(TAB, "http://news.example/login", "keep"), "DONE signed in");
    noted();
    settle();
    pc.restart();
    assert_eq!(pc.page(TAB, "http://news.example/show", "keep"), KEPT, "the other site's are kept");
    assert_eq!(pc.page(TAB, "http://td.com/show", "keep"), LASTING_ONLY);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_lasting_only_when_chosen() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep lasting"), "DONE signed in");
    settle();
    assert!(!profile_dir().unwrap().join(session::FILE).exists(), "nothing is noted");
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep lasting"), LASTING_ONLY);
}

/// Every cookie kind a site sets: on localhost the secure ones (it counts as secure over
/// http), on a name of its own one for the whole domain and one for that host only.
const LOCAL_JAR: &str = "Set-Cookie: plain=1; Path=/\r\n\
Set-Cookie: __Host-h=1; Secure; Path=/\r\n\
Set-Cookie: __Secure-s=1; Secure; Path=/\r\n\
Set-Cookie: lax=1; SameSite=Lax; Path=/\r\n\
Set-Cookie: strict=1; SameSite=Strict; Path=/\r\n\
Set-Cookie: none=1; SameSite=None; Secure; Path=/\r\n\
Set-Cookie: part=1; SameSite=None; Secure; Partitioned; Path=/\r\n\
Set-Cookie: high=1; Priority=High; Path=/\r\n\
Set-Cookie: deep=1; Path=/deep\r\n";
const NEWS_JAR: &str = "Set-Cookie: one_host=1; Path=/\r\n\
Set-Cookie: whole=1; Domain=news.example; Path=/\r\n\
Set-Cookie: lax=1; SameSite=Lax; Path=/\r\n\
Set-Cookie: strict=1; SameSite=Strict; Path=/\r\n\
Set-Cookie: high=1; Priority=High; Path=/\r\n\
Set-Cookie: deep=1; Domain=news.example; Path=/deep\r\n";

/// The profile's cookies as the browser lists them, sorted; only what makes them the same.
fn jar() -> Vec<String> {
    let page = with(|p| p.get(TAB).and_then(|x| x.webview.clone())).expect("the page is open");
    let reply = std::rc::Rc::new(std::cell::RefCell::new(None));
    let into = std::rc::Rc::clone(&reply);
    session::ask(&page, session::LIST, json!({}), move |r| *into.borrow_mut() = Some(r));
    let listed = wait_for(Duration::from_secs(20), || reply.borrow_mut().take()).expect("no answer");
    let listed = listed.expect("the cookies weren't listed");
    let fields = ["name", "value", "domain", "path", "secure", "httpOnly", "sameSite", "priority", "session", "partitionKey"];
    let mut rows: Vec<String> = listed["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| fields.iter().map(|f| format!("{f}={}", c.get(*f).unwrap_or(&Value::Null))).collect::<Vec<_>>().join(" "))
        .collect();
    rows.sort();
    rows
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_cookies_come_back_as_they_were() {
    let pc = Pc::new();
    pc.site.set("/jar", LOCAL_JAR, "<title>DONE local jar</title>");
    let local = pc.url("/jar").replace("127.0.0.1", "localhost");
    assert_eq!(pc.page(TAB, &local, "keep"), "DONE local jar");
    pc.site.set("/news", NEWS_JAR, "<title>DONE news jar</title>");
    assert_eq!(pc.page(TAB, "http://news.example/news", "keep"), "DONE news jar");
    let before = jar();
    assert_eq!(before.len(), 15, "every cookie was set: {before:#?}");
    noted();
    settle();
    pc.restart();
    assert_eq!(pc.page(TAB, "http://news.example/", "keep"), "DONE");
    assert_eq!(jar(), before);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_clearing_cookies_forgets_them() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    let file = noted();
    assert_eq!(ask("browser_clear_browsing_data", &[json!("cookies")])["error"], json!("cancelled"));
    assert!(file.is_file(), "the person said no");
    person_presses(true);
    let cleared = ask("browser_clear_browsing_data", &[json!("cookies")]);
    assert_eq!(cleared["ok"], json!(true), "{cleared}");
    assert!(!file.exists(), "the noted cookies went with the others");
    settle();
    assert!(!file.exists(), "and no later note brings them back");
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep"), "DONE cookie=lost session=lost storage=kept database=kept");
}
