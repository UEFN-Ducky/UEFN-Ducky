//! The Hello lock on a real WebView2, with a stand-in for Windows Hello: sign in, quit, look
//! at the folder's bytes, open again, unlock, as a person does.
//!
//! `cargo test -p ducky-launcher --lib live_ -- --ignored --test-threads=1`.
//!
//! A child of `browser_pane.rs`, beside the harness it uses.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use backend::api::browser_vault_box::{self as vault_box, State};
use serde_json::{json, Value};

use super::environment::account_dir;
use super::live::*;
use super::lock::stand_in::{self, Mode};
use super::{account_is, close_all, open, set_bounds, with};

const CAROL: &str = "a_3333333333333333";
const DAVE: &str = "a_4444444444444444";
const PRIVATE_TAB: &str = "plugin:browser:browser~private1";
/// Long and odd, so finding it in the folder's bytes is no accident.
const TOKEN: &str = "ducky-locked-login-9c41e7b2f05a";
const SIGN_IN: &str = "/lock-login";

/// The stand-in answers for Hello while the test runs; the real one is back after it.
struct Hello;

impl Hello {
    fn answering(mode: Mode) -> Hello {
        stand_in::off();
        stand_in::set(mode);
        Hello
    }
}

impl Drop for Hello {
    fn drop(&mut self) {
        stand_in::off();
    }
}

/// Signs in with [`TOKEN`] everywhere the test site's `/show` looks.
fn sign_in(pc: &Pc, logins: &str) {
    let cookies = format!("Set-Cookie: lasting={TOKEN}; Max-Age=864000; HttpOnly; Path=/\r\nSet-Cookie: sess={TOKEN}; HttpOnly; Path=/\r\n");
    let page = format!(
        r#"<!doctype html><title>x</title><script>
localStorage.setItem('token','{TOKEN}');
const r=indexedDB.open('d',1);r.onupgradeneeded=()=>r.result.createObjectStore('s');
r.onsuccess=()=>{{const t=r.result.transaction('s','readwrite');t.objectStore('s').put('{TOKEN}','k');
t.oncomplete=()=>{{document.title='DONE signed in'}}}};</script>"#
    );
    pc.site.set(SIGN_IN, &cookies, &page);
    assert_eq!(pc.page(TAB, SIGN_IN, logins), "DONE signed in");
}

/// Ducky closes as it does for the person: the pages go, the browser lets go, logins lock.
fn close_ducky() {
    close_all()();
}

fn pane_state(tab: &str) -> Value {
    ask("browser_pane_state", &[json!(tab)])
}

/// Open the saved page that shows the login, and see it wait locked, nobody asked.
fn open_locked(pc: &Pc, tab: &str, logins: &str) {
    with(|p| p.get(tab).map(|x| x.title.clear()));
    assert_eq!(open(tab, &pc.url("/show"), "main", logins)["ok"], json!(true));
    with(|p| p.get(tab).map(|x| x.take_focus = false));
    set_bounds(tab, [0.0, 0.0, 1200.0, 800.0], [1200.0, 800.0], true, "", Vec::new());
    let state = wait_for(Duration::from_secs(10), || Some(pane_state(tab)).filter(|s| s["locked"] == json!("locked")));
    let state = state.unwrap_or_else(|| panic!("never locked: {}", pane_state(tab)));
    assert_eq!(state["ready"], json!(false), "{state}");
    assert!(!state["locked_why"].as_str().unwrap_or_default().is_empty(), "{state}");
}

fn unlock() -> Value {
    ask("browser_pane_logins", &[json!("unlock")])
}

fn every_file(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            every_file(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The folder holds the vault and nothing a thief could read: no cookie file, no token as
/// text, in UTF-8 or in the UTF-16 local storage keeps.
fn assert_no_login_in(dir: &Path) {
    let mut files = Vec::new();
    every_file(dir, &mut files);
    assert!(!files.is_empty(), "the vault is there");
    let wide: Vec<u8> = TOKEN.encode_utf16().flat_map(u16::to_le_bytes).collect();
    for file in files {
        assert_ne!(file.file_name().unwrap_or_default(), "Cookies", "{}", file.display());
        let bytes = std::fs::read(&file).unwrap_or_default();
        assert!(!contains(&bytes, TOKEN.as_bytes()) && !contains(&bytes, &wide), "the token is readable in {}", file.display());
    }
}

/// What is in the folder now: every file with its size and last change.
fn snapshot(dir: &Path) -> Vec<(PathBuf, u64, Option<SystemTime>)> {
    let mut files = Vec::new();
    every_file(dir, &mut files);
    let mut seen: Vec<_> = files
        .into_iter()
        .map(|f| {
            let meta = std::fs::metadata(&f).ok();
            let (len, changed) = meta.map_or((0, None), |m| (m.len(), m.modified().ok()));
            (f, len, changed)
        })
        .collect();
    seen.sort();
    seen
}

/// Signed in with the lock, Ducky closed and started again: the saved page waits locked.
fn locked_after_restart(pc: &Pc, logins: &str) -> PathBuf {
    sign_in(pc, "lock");
    let dir = account_dir().unwrap();
    close_ducky();
    assert!(matches!(vault_box::state(&dir), State::Locked));
    pc.restart();
    open_locked(pc, TAB, logins);
    dir
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_locked_login_comes_back() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    sign_in(&pc, "lock");
    let dir = account_dir().unwrap();
    close_ducky();
    assert!(matches!(vault_box::state(&dir), State::Locked));
    assert_no_login_in(&dir);
    pc.restart();
    open_locked(&pc, TAB, "lock");
    assert_eq!(stand_in::asked(), 0, "opening a page asks nobody");
    assert_eq!(unlock(), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), KEPT);
    assert_eq!(stand_in::asked(), 1);
    assert_eq!(pane_state(TAB)["locked"], json!(""));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_cancel_keeps_everything() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    let dir = locked_after_restart(&pc, "lock");
    stand_in::set(Mode::Cancel);
    for _ in 0..2 {
        let answer = unlock();
        assert_eq!((&answer["ok"], &answer["error"]), (&json!(false), &json!("cancelled")), "{answer}");
        assert_eq!(pane_state(TAB)["locked"], json!("locked"));
        assert!(matches!(vault_box::state(&dir), State::Locked));
    }
    stand_in::set(Mode::Yes);
    assert_eq!(unlock(), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), KEPT);
    assert_eq!(stand_in::asked(), 3);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_private_page_while_locked() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    let dir = locked_after_restart(&pc, "lock");
    let before = snapshot(&dir);
    assert_eq!(pc.page(PRIVATE_TAB, "/show", "private"), LOST, "a private page sees no saved login");
    assert_eq!(snapshot(&dir), before, "a private page leaves nothing in the account's folder");
    assert_eq!(stand_in::asked(), 0);
    pc.hide(PRIVATE_TAB);
    set_bounds(TAB, [0.0, 0.0, 1200.0, 800.0], [1200.0, 800.0], true, "", Vec::new());
    assert_eq!(unlock(), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), KEPT);
}

/// Until the review of Dec 23 2026 a private page (and the warm start) opened first found out
/// nothing about the lock and used the locked folder itself.
#[test]
#[ignore = "starts a real WebView2"]
fn live_the_locked_folder_is_left_alone_whatever_opens_first() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    sign_in(&pc, "lock");
    let dir = account_dir().unwrap();
    pc.restart();
    let before = snapshot(&dir);
    assert_eq!(super::warm::warm(), json!({"ok": true, "warm": false}), "nothing to warm while locked");
    assert_eq!(pc.page(PRIVATE_TAB, "/show", "private"), LOST);
    assert_eq!(snapshot(&dir), before);
    open_locked(&pc, TAB, "lock");
    assert_eq!(unlock(), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), KEPT);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_quitting_with_every_page_closed_still_locks() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    sign_in(&pc, "lock");
    let dir = account_dir().unwrap();
    super::close(TAB);
    assert!(matches!(vault_box::state(&dir), State::Open), "open while Ducky runs");
    close_ducky();
    assert!(matches!(vault_box::state(&dir), State::Locked));
    assert_no_login_in(&dir);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_lock_now_and_open_again() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    sign_in(&pc, "lock");
    let dir = account_dir().unwrap();
    assert_eq!(ask("browser_pane_logins", &[json!("lock")]), json!({"ok": true}));
    assert!(matches!(vault_box::state(&dir), State::Locked));
    assert_no_login_in(&dir);
    let state = pane_state(TAB);
    assert_eq!((&state["locked"], &state["ready"]), (&json!("locked"), &json!(false)), "{state}");
    assert!(!with(|p| p.get(TAB).unwrap().shown()), "no dark window over the locked screen");
    with(|p| p.get(TAB).map(|x| x.title.clear()));
    super::navigate(TAB, &pc.url("/show"));
    assert_eq!(unlock(), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), KEPT, "also the cookie without an end date");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_reset_hello_starts_empty_and_locks_again() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    let dir = locked_after_restart(&pc, "lock");
    stand_in::set(Mode::Gone);
    assert_eq!(unlock()["vault"], json!("gone"));
    person_presses(false);
    assert_eq!(ask("browser_pane_logins", &[json!("fresh")])["error"], json!("cancelled"));
    assert_eq!(pane_state(TAB)["locked"], json!("gone"));
    stand_in::set(Mode::Yes); // the new key
    person_presses(true);
    let asked = stand_in::asked();
    assert_eq!(ask("browser_pane_logins", &[json!("fresh")]), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), LOST, "an empty Browser");
    assert_eq!(stand_in::asked(), asked + 1, "Hello made its key once");
    let aside = std::fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("logins.vault.lost-"));
    assert!(aside, "the old vault is kept for a while");
    close_ducky();
    assert!(matches!(vault_box::state(&dir), State::Locked), "the lock goes on with the new key");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_forgetting_deletes_locked_logins_too() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    let dir = locked_after_restart(&pc, "keep");
    person_presses(true);
    let answer = ask("browser_pane_logins", &[json!("forget")]);
    // A file in use can't take a new name, not even its own.
    let mut left = Vec::new();
    every_file(&dir, &mut left);
    left.retain(|file| std::fs::rename(file, file).is_err());
    assert_eq!(answer, json!({"ok": true}), "in use: {left:?}");
    assert_eq!(questions().len(), 1, "Ducky's own box asked");
    assert_eq!(pc.answer(TAB), LOST);
    assert_eq!(stand_in::asked(), 0);
    assert!(!dir.join("logins.vault").exists());
}

/// Signed out with the lock on, then the first sign-in to Ducky: the account takes the locked
/// logins over, still locked.
#[test]
#[ignore = "starts a real WebView2"]
fn live_first_sign_in_takes_locked_logins_over() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    locked_after_restart(&pc, "lock");
    account_is(CAROL);
    let state = wait_for(Duration::from_secs(20), || Some(pane_state(TAB)).filter(|s| s["locked"] == json!("locked")));
    assert!(state.is_some(), "{}", pane_state(TAB));
    assert_eq!(folders(&pc.local), [account_dir().unwrap()], "the signed-out folder became the account's");
    assert_eq!(unlock(), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), KEPT);
    assert_eq!(stand_in::asked(), 1);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_lock_turned_off_asks_once() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    let dir = locked_after_restart(&pc, "keep");
    assert_eq!(unlock(), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), KEPT);
    assert_eq!(stand_in::asked(), 1);
    close_ducky();
    assert!(matches!(vault_box::state(&dir), State::Open), "no lock any more");
    pc.restart();
    assert_eq!(pc.page(TAB, "/show", "keep"), KEPT);
    assert_eq!(pane_state(TAB)["locked"], json!(""));
    assert_eq!(stand_in::asked(), 1, "never asked again");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_account_switch_locks_the_old_one() {
    let _hello = Hello::answering(Mode::Yes);
    let pc = Pc::new();
    account_is(CAROL);
    sign_in(&pc, "lock");
    let carol = account_dir().unwrap();
    account_is(DAVE);
    let locked = wait_for(Duration::from_secs(20), || matches!(vault_box::state(&carol), State::Locked).then_some(()));
    assert!(locked.is_some(), "Carol's logins locked once her pages closed");
    assert_no_login_in(&carol);
    assert_eq!(pc.page(TAB, "/show", "lock"), LOST, "Dave sees nothing of Carol's");
    assert_eq!(stand_in::asked(), 0);
    account_is(CAROL);
    let gone = wait_for(Duration::from_secs(5), || with(|p| p.list.is_empty()).then_some(()));
    assert!(gone.is_some(), "Dave's page closed with his account");
    open_locked(&pc, TAB, "lock");
    assert_eq!(unlock(), json!({"ok": true}));
    assert_eq!(pc.answer(TAB), KEPT);
    assert_eq!(stand_in::asked(), 1);
}
