//! The person's profiles on a real WebView2: two logins on one website at once, both there after a
//! restart, and one gone for good when its profile is removed.
//!
//! `cargo test -p ducky-launcher --lib live_profile -- --ignored --test-threads=1`.

use std::path::PathBuf;

use serde_json::json;
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_13;
use windows::core::Interface;

use super::environment::profile_dir;
use super::live::*;
use super::lock::stand_in;
use super::{close, profiles, read_pwstr, with};

/// A page tab in a window of the profile "work1a", and one of "home22".
pub(super) const WORK: &str = "plugin:browser:browser~uwork1abc9de::t1";
const HOME: &str = "plugin:browser:browser~uhome22abcde::t1";

/// The stand-in answers Yes for Windows Hello until the test ends, also when it fails.
struct Hello;

impl Hello {
    fn says_yes() -> Hello {
        stand_in::off();
        stand_in::set(stand_in::Mode::Yes);
        Hello
    }
}

impl Drop for Hello {
    fn drop(&mut self) {
        stand_in::off();
    }
}

fn folder(profile: &str) -> PathBuf {
    profiles::folder(&profile_dir().unwrap().join("EBWebView"), profile)
}

/// The folder WebView2 itself names for the page in `tab`.
fn webview2s_own(tab: &str) -> PathBuf {
    let page = with(|p| p.get(tab).and_then(|x| x.webview.clone())).unwrap();
    let profile = unsafe { page.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()) }.unwrap();
    read_pwstr(|p| unsafe { profile.ProfilePath(p) }).into()
}

fn remove(six: &str) -> serde_json::Value {
    ask("browser_pane_logins", &[json!("profile_remove"), json!(json!({"profile": six}).to_string())])
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_profiles_keep_their_logins_apart() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(WORK, "/show", "keep"), LOST, "another profile starts signed out");
    assert_eq!(pc.page(WORK, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(HOME, "/show", "keep"), LOST);
    // Locking, clearing and removing all go by these folders.
    for (tab, profile) in [(TAB, ""), (WORK, "ducky-work1a"), (HOME, "ducky-home22")] {
        assert_eq!(webview2s_own(tab).canonicalize().unwrap(), folder(profile).canonicalize().unwrap());
    }
    pc.restart();
    // The added one first: it needs no page of the main profile.
    assert_eq!(pc.page(WORK, "/show", "keep"), KEPT);
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
    assert_eq!(pc.page(HOME, "/show", "keep"), LOST);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_profile_closed_and_opened_again_is_still_signed_in() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    assert_eq!(pc.page(WORK, "/login", "keep"), "DONE signed in");
    // Its last page goes, the browser stays for the main profile's.
    close(WORK);
    assert!(wait_for(std::time::Duration::from_secs(10), || with(|p| p.leaving.is_empty()).then_some(())).is_some());
    assert_eq!(pc.page(WORK, "/show", "keep"), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_profile_removed_is_gone_and_the_others_stay() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(WORK, "/login", "keep"), "DONE signed in");
    assert_eq!(remove("work1a")["error"], json!("cancelled"), "the person said no");
    assert_eq!(pc.page(WORK, "/show", "keep"), KEPT);
    person_presses(true);
    let its_folder = webview2s_own(WORK);
    assert_eq!(remove("work1a"), json!({"ok": true}));
    assert!(with(|p| p.list.iter().all(|x| x.id != WORK)), "its pages closed");
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
    assert_eq!(remove("")["ok"], json!(false), "never the main one");
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
    assert!(!its_folder.exists(), "nothing of it is left on the disk");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_profile_logins_lock_with_the_others() {
    let _hello = Hello::says_yes();
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/login", "keep lock"), "DONE signed in");
    assert_eq!(pc.page(WORK, "/login", "keep lock"), "DONE signed in");
    let cookies = [TAB, WORK].map(|tab| webview2s_own(tab).join("Network").join("Cookies"));
    assert!(cookies.iter().all(|file| file.is_file()), "{cookies:?}");
    pc.restart();
    assert!(!cookies.iter().any(|file| file.exists()), "readable while locked");
    pc.open(WORK, "/show", "keep lock");
    assert_eq!(ask("browser_pane_state", &[json!(WORK)])["locked"], json!("locked"));
    assert_eq!(ask("browser_pane_logins", &[json!("unlock")]), json!({"ok": true}));
    assert_eq!(pc.answer(WORK), KEPT);
    assert_eq!(pc.page(TAB, "/show", "keep lock"), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_profile_goes_with_a_page_and_never_with_a_private_one() {
    let pc = Pc::new();
    let private = "plugin:browser:browser~privateab12c::t1";
    assert_eq!(pc.page(WORK, "/login", "keep"), "DONE signed in");
    assert_eq!(with(|p| p.get(WORK).map(|x| x.profile.clone())).unwrap(), "ducky-work1a");
    assert_eq!(pc.page("plugin:maps:map~uwork1abc9de::t1", "/show", "keep"), LOST, "another plugin's page is private");
    assert_eq!(pc.page(private, "/show", "keep"), LOST);
    assert_eq!(pc.page(private, "/login", "keep"), "DONE signed in");
    assert_eq!(pc.page(HOME, "/show", "keep"), LOST);
}
