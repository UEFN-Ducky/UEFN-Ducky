//! The warm start on a real WebView2: sooner, gone when unused, and the logins it signs in to
//! are the person's own.
//!
//! `cargo test -p ducky-launcher --lib live_warm -- --ignored --test-threads=1`. Needs 2 GB of
//! free memory, or nothing is warmed.

use backend::api::account::vault::browser_running;

use super::live::*;
use super::*;

const PAGE: &str = "/warm";

/// Warm the browser and wait until its control is ready.
fn warmed() {
    assert_eq!(warm::warm()["warm"], json!(true), "nothing was warmed");
    assert!(wait_for(Duration::from_secs(30), || warm::ready().then_some(())).is_some(), "the warm control never came");
}

/// From a fresh start to the first page's answer, warmed first or not.
fn first_page(pc: &Pc, warm_first: bool) -> Duration {
    warm::drop_it();
    pc.restart();
    if warm_first {
        warmed();
    }
    let start = Instant::now();
    assert_eq!(pc.page(TAB, PAGE, "keep"), "DONE warm");
    start.elapsed()
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_warm_start_is_faster() {
    let pc = Pc::new();
    pc.site.set(PAGE, "", "<!doctype html><title>DONE warm</title>");
    // In turns, so the disk cache and the PC's load favour neither.
    let (mut cold, mut hot) = (Vec::new(), Vec::new());
    for _ in 0..10 {
        cold.push(first_page(&pc, false));
        hot.push(first_page(&pc, true));
    }
    let taken = warm::taken();
    let (cold, hot) = (median(cold), median(hot));
    assert!(taken >= 10, "pages took {taken} of 10 warm controls");
    // On a fast PC a cold start is short as a whole: there half the time counts.
    assert!(cold >= hot + Duration::from_millis(250) || cold >= hot * 2, "cold {cold:?}, warm {hot:?}");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_unused_warm_page_goes() {
    let pc = Pc::new();
    warmed();
    let profile = profile_dir().unwrap();
    assert!(browser_running(&profile), "no browser was started");
    let gone = wait_for(warm::UNUSED + Duration::from_secs(20), || (!warm::ready() && !browser_running(&profile)).then_some(()));
    assert!(gone.is_some(), "the unused warm browser stayed");
    assert!(with(|p| p.env.is_none()));
    // Still a page opens as usual afterwards.
    pc.site.set(PAGE, "", "<!doctype html><title>DONE warm</title>");
    assert_eq!(pc.page(TAB, PAGE, "keep"), "DONE warm");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_warm_page_keeps_the_logins() {
    let pc = Pc::new();
    warmed();
    let before = warm::taken();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert_eq!(warm::taken(), before + 1, "the page didn't take the warm control");
    warm::drop_it();
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
}
