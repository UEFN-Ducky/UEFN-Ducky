//! The Browser's disk tidying and its sleep check on a real WebView2: a cleared cache keeps
//! every login, and a page the person still needs is never put to sleep.
//!
//! `cargo test -p ducky-launcher --lib live_ -- --ignored --test-threads=1`.

use std::path::Path;

use super::live::*;
use super::*;

/// About 1 MB, cached for a day: something for the cache to hold.
fn big_page() -> String {
    format!("<!doctype html><title>DONE</title><!--{}-->", "x".repeat(1 << 20))
}

/// Whether the whole big page is in the cache of `profile`: anything big gets a file of its own there
/// (`f_…`), beside tables that stay the same size when they are empty.
fn big_page_cached(eb: &Path, profile: &str) -> bool {
    let list = std::fs::read_dir(profiles::folder(eb, profile).join("Cache").join("Cache_Data"));
    let mut files = list.into_iter().flatten().flatten();
    files.any(|f| f.file_name().to_string_lossy().starts_with("f_") && f.metadata().is_ok_and(|m| m.len() > 1 << 20))
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_cache_clear_keeps_the_login() {
    let pc = Pc::new();
    pc.site.set("/cached", "Cache-Control: max-age=86400\r\n", &big_page());
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(TAB, "/cached", "keep"), "DONE");
    let eb = profile_dir().unwrap().join("EBWebView");
    // The browser writes its cache a moment after the page shows.
    let cached = wait_for(Duration::from_secs(20), || big_page_cached(&eb, "").then(|| disk::cache_bytes(&eb)));
    let cached = cached.unwrap_or_else(|| panic!("the page was never cached: {} bytes", disk::cache_bytes(&eb)));
    let account = environment::account_dir().unwrap();
    disk::clear_cache(account.clone());
    let stamped = wait_for(Duration::from_secs(30), || account.join("tidied.json").is_file().then_some(()));
    assert!(stamped.is_some(), "the cache was never cleared");
    assert!(wait_for(Duration::from_secs(10), || (!big_page_cached(&eb, "")).then_some(())).is_some(), "the page is still cached");
    assert!(disk::cache_bytes(&eb) + 1_000_000 < cached, "{} of {cached} bytes still cached", disk::cache_bytes(&eb));
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_cache_clear_reaches_every_open_profile() {
    let pc = Pc::new();
    pc.site.set("/cached", "Cache-Control: max-age=86400\r\n", &big_page());
    for tab in [TAB, "plugin:browser:browser~uwork1abc9de::t1"] {
        assert_eq!(pc.page(tab, "/cached", "keep"), "DONE");
    }
    let eb = profile_dir().unwrap().join("EBWebView");
    let both = |cached: bool| ["", "ducky-work1a"].iter().all(|profile| big_page_cached(&eb, profile) == cached).then_some(());
    assert!(wait_for(Duration::from_secs(20), || both(true)).is_some(), "the page was never cached in both");
    let account = environment::account_dir().unwrap();
    disk::clear_cache(account.clone());
    assert!(wait_for(Duration::from_secs(30), || account.join("tidied.json").is_file().then_some(())).is_some(), "never cleared");
    assert!(wait_for(Duration::from_secs(10), || both(false)).is_some(), "the page is still cached");
}

/// The app's answer to "may this tab sleep?", as the Browser's page asks it. On a busy PC a page
/// can miss the time limit: it stays, and is asked again.
fn may_sleep(tab: &str) -> Value {
    let mut answer = Value::Null;
    for _ in 0..5 {
        answer = ask("browser_pane_command", &[json!(tab), json!("can_sleep"), Value::Null]);
        assert_eq!(answer["ok"], json!(true), "{answer}");
        if answer["why"] != json!(sleep::NO_ANSWER) {
            break;
        }
        assert_eq!(answer["sleep"], json!(false), "{answer}");
    }
    answer
}

/// The tab in the background, its page done loading.
fn behind_the_others(pc: &Pc, tab: &str) {
    pc.hide(tab);
    let settled = wait_for(Duration::from_secs(10), || with(|p| p.get(tab).is_some_and(|x| x.ready && !x.loading)).then_some(()));
    assert!(settled.is_some(), "{tab} never finished loading");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_with_typed_text_stays() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/button", "keep"), "DONE ready");
    click_and_type(TAB, "half a post");
    behind_the_others(&pc, TAB);
    let answer = may_sleep(TAB);
    assert_eq!((answer["sleep"].clone(), answer["why"].clone()), (json!(false), json!(sleep::TYPED)), "{answer}");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_plain_page_may_sleep() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    behind_the_others(&pc, TAB);
    assert_eq!(may_sleep(TAB), json!({"ok": true, "sleep": true, "why": ""}));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_on_screen_stays() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let answer = may_sleep(TAB);
    assert_eq!((answer["sleep"].clone(), answer["why"].clone()), (json!(false), json!(sleep::ON_SCREEN)), "{answer}");
}
