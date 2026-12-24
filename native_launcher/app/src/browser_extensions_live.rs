//! The person's extensions on a real WebView2: one runs only where it is on, keeps its data over a
//! new version and loses it when it is removed, and one comes from the real Chrome Web Store.
//!
//! `cargo test -p ducky-launcher --lib live_ -- --ignored --test-threads=1`.
//!
//! A child of `browser_pane.rs`, beside the harness in `browser_live_tests.rs`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use super::live::*;
use super::*;

/// A page of the second profile, `work1a`.
const WORK_TAB: &str = "plugin:browser:browser~uwork1abc9de::t1";
const PLAIN: &str = "DONE plain";
/// uBlock Origin Lite: asks for every site and blocks by rules, as our own blocker does.
const STORE_ID: &str = "ddkjiahejlhfcafbddmgiahcphecmpfh";

/// The test's own extension: on news.example it says its version, and the first version that ever ran
/// here, which it keeps in its storage.
fn made(pc: &Pc, version: &str) -> PathBuf {
    let folder = pc.local.join(format!("made-{version}"));
    std::fs::create_dir_all(&folder).unwrap();
    let manifest = json!({
        "manifest_version": 3, "name": "Page marker", "version": version, "description": "For tests",
        "permissions": ["storage"],
        "content_scripts": [{"matches": ["http://news.example/*"], "js": ["page.js"], "run_at": "document_end"}],
    });
    std::fs::write(folder.join("manifest.json"), manifest.to_string()).unwrap();
    let script = "(async()=>{const now=chrome.runtime.getManifest().version;\
        const {first=now}=await chrome.storage.local.get('first');await chrome.storage.local.set({first});\
        document.title='DONE '+now+' first '+first})()";
    std::fs::write(folder.join("page.js"), script).unwrap();
    folder
}

/// What the page says in `tab`: the extension's words, or [`PLAIN`] when none ran.
fn says(pc: &Pc, tab: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let page = "<!doctype html><title>x</title><script>setTimeout(()=>{if(document.title==='x')document.title='DONE plain'},3000)</script>";
    pc.site.set("/marked", "", page);
    // An address of its own each time: the Browser doesn't load a page again that it already shows.
    pc.page(tab, &format!("http://news.example/marked?{}", NEXT.fetch_add(1, Ordering::Relaxed)), "keep")
}

/// `browser_pane_logins(action, …)`; an answer may wait for the store.
fn act(action: &str, arg: Value) -> Value {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let id = format!("extensions-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    assert!(call(&id, "browser_pane_logins", &[json!(action), json!(arg.to_string())]));
    later_answer(&id, Duration::from_secs(180))
}

fn rows(profile: &str) -> Vec<Value> {
    let answer = act("extensions", json!({"profile": profile}));
    assert_eq!(answer["ok"], json!(true), "{answer}");
    answer["extensions"].as_array().unwrap().clone()
}

/// The browser of the main profile gets what the list says now.
fn settle() {
    let done = Rc::new(Cell::new(false));
    let told = Rc::clone(&done);
    shield::settle_extensions("", move |_| told.set(true));
    assert!(wait_for(Duration::from_secs(30), || done.get().then_some(())).is_some(), "the browser never settled");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_extension_runs_only_where_it_is_on() {
    let pc = Pc::new();
    let id = extensions::add_for_test(&made(&pc, "1.0"), "");
    assert_eq!(says(&pc, TAB), "DONE 1.0 first 1.0");
    assert_eq!(says(&pc, WORK_TAB), PLAIN, "not in the second profile");
    assert!(rows("work1a").is_empty());

    let ok = json!({"ok": true});
    assert_eq!(act("extension_set", json!({"profile": "", "id": id, "on": false})), ok);
    assert_eq!(says(&pc, TAB), PLAIN, "switched off");
    assert_eq!(rows("")[0]["on"], json!(false));
    assert_eq!(act("extension_set", json!({"profile": "", "id": id, "on": true})), ok);
    assert_eq!(says(&pc, TAB), "DONE 1.0 first 1.0", "on again");
    assert!(questions().is_empty(), "a switch asks nothing");

    pc.restart();
    assert_eq!(says(&pc, TAB), "DONE 1.0 first 1.0", "after a restart");
    let other = act("extension_set", json!({"profile": "work1a", "id": id, "on": true}));
    assert_eq!(other["ok"], json!(false), "it was never added there");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_new_version_keeps_what_the_extension_saved() {
    let pc = Pc::new();
    let id = extensions::add_for_test(&made(&pc, "1.0"), "");
    assert_eq!(says(&pc, TAB), "DONE 1.0 first 1.0");
    assert_eq!(extensions::add_for_test(&made(&pc, "1.1"), ""), id);
    settle();
    assert_eq!(says(&pc, TAB), "DONE 1.1 first 1.0", "while the Browser is open");

    // While it is closed: the old version's folder is gone before the browser starts.
    pc.restart();
    extensions::add_for_test(&made(&pc, "1.2"), "");
    assert_eq!(says(&pc, TAB), "DONE 1.2 first 1.0");
    let folder = super::super::app_data().join("browser_extensions").join(LOCAL).join(&id);
    assert!(folder.join("1.2").is_dir() && !folder.join("1.1").exists());
    assert_eq!(rows("")[0]["error"], json!(""));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_removed_extension_goes_with_its_data() {
    let pc = Pc::new();
    let id = extensions::add_for_test(&made(&pc, "1.0"), "");
    assert_eq!(says(&pc, TAB), "DONE 1.0 first 1.0");
    let arg = json!({"profile": "", "id": id});
    person_presses(false);
    assert_eq!(act("extension_remove", arg.clone()), json!({"ok": false, "error": "cancelled"}));
    assert_eq!(says(&pc, TAB), "DONE 1.0 first 1.0");
    person_presses(true);
    assert_eq!(act("extension_remove", arg), json!({"ok": true}));
    person_presses(false);
    let asked = questions();
    assert!(asked.len() == 2 && asked[0].contains("“Page marker”"), "{asked:?}");
    assert_eq!(says(&pc, TAB), PLAIN);
    assert!(rows("").is_empty());
    assert!(!super::super::app_data().join("browser_extensions").join(LOCAL).join(&id).exists());

    // Added again it knows nothing of before.
    extensions::add_for_test(&made(&pc, "2.0"), "");
    settle();
    assert_eq!(says(&pc, TAB), "DONE 2.0 first 2.0");
}

#[test]
#[ignore = "starts a real WebView2 and fetches from the Chrome Web Store"]
fn live_store_extension() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let link = format!("https://chromewebstore.google.com/detail/ublock-origin-lite/{STORE_ID}");
    person_presses(false);
    let refused = act("extension_add", json!({"profile": "", "link": link}));
    assert_eq!(refused, json!({"ok": false, "error": "cancelled"}));
    assert!(rows("").is_empty());

    person_presses(true);
    assert_eq!(act("extension_add", json!({"profile": "", "link": link})), json!({"ok": true}));
    person_presses(false);
    let asked = questions();
    assert!(asked.len() == 2 && asked[1].contains("uBlock Origin Lite") && asked[1].contains("•"), "{asked:?}");
    let rows = rows("");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!((&row["id"], &row["on"], &row["popup"], &row["error"]), (&json!(STORE_ID), &json!(true), &json!(true), &json!("")), "{row}");
    assert!(row["icon"].as_str().is_some_and(|icon| icon.starts_with("data:image/png;base64,")));
    assert!(row["rights"].as_array().is_some_and(|rights| !rights.is_empty()));
    let wanted = extensions::wanted("");
    assert!(wanted.len() == 1 && !wanted[0].fresh, "the browser has it: {wanted:?}");

    // Its files are still the proven ones after the browser used them.
    pc.restart();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let wanted = extensions::wanted("");
    assert!(wanted.len() == 1 && !wanted[0].fresh && wanted[0].folder.join("manifest.json").is_file(), "{wanted:?}");
    let no_link = act("extension_add", json!({"profile": "", "link": "https://example.com/"}));
    assert_eq!(no_link["ok"], json!(false));
}
