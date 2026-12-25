//! Live tests of the dialog window ([`super::ask`]): a real WebView2, `--ignored`.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;
use webview2_com::ExecuteScriptCompletedHandler;
use windows::core::HSTRING;

use super::super::with as ui;
use super::live::{person_presses, questions, wait_for, Pc, Site, TAB};
use super::{ask, close, guard};

/// Stands in for Ducky's dialog page: says its size, and a test presses its buttons.
const CARD: &str = r#"<!doctype html><title>ask</title><script>
const say=(word)=>chrome.webview.postMessage(JSON.stringify(word));
chrome.webview.addEventListener('message',(e)=>{window.asked=e.data;say({size:[400,180]})});
window.press=(button,more)=>say({id:asked.id,button,...more});</script>"#;

/// Real dialogs for one test, on a small server that stands in for Ducky's own.
pub(super) struct Dialogs;

impl Dialogs {
    pub(super) fn new() -> Dialogs {
        let own = Site::start();
        own.set("/ask.html", "", CARD);
        ui(|u| u.url = Some(format!("http://127.0.0.1:{}/", own.port)));
        ask::FOR_REAL.set(true);
        Dialogs
    }

    /// Wait for a dialog of this kind and press a button in it.
    pub(super) fn press(&self, kind: &str, button: &str, more: Value) {
        let script = format!("window.asked && asked.kind === '{kind}' ? (press('{button}', {more}), 'pressed') : 'no'");
        let pressed = wait_for(Duration::from_secs(30), || {
            let (page, _) = ask::on_screen("main")?;
            (run(&page, &script) == "\"pressed\"").then_some(())
        });
        assert!(pressed.is_some(), "no {kind} came up");
    }
}

impl Drop for Dialogs {
    fn drop(&mut self) {
        ask::reset();
        ask::FOR_REAL.set(false);
    }
}

fn run(page: &ICoreWebView2, script: &str) -> String {
    let said = Rc::new(RefCell::new(None));
    let heard = Rc::clone(&said);
    let done = ExecuteScriptCompletedHandler::create(Box::new(move |_, answer| {
        *heard.borrow_mut() = Some(answer);
        Ok(())
    }));
    unsafe { page.ExecuteScript(&HSTRING::from(script), &done) }.unwrap();
    wait_for(Duration::from_secs(10), || said.borrow_mut().take()).unwrap_or_default()
}

fn question(pane: &str) -> ask::Ask {
    ask::Ask { kind: "confirm", pane: pane.into(), fields: json!({"title": "Remove Duck?"}), plain: "Remove Duck?".into() }
}

fn answer_of(question: ask::Ask) -> Rc<RefCell<Option<bool>>> {
    let said = Rc::new(RefCell::new(None));
    let heard = Rc::clone(&said);
    guard::ask(question, move |yes| *heard.borrow_mut() = Some(yes));
    said
}

fn wait_answer(said: &Rc<RefCell<Option<bool>>>) -> Option<bool> {
    wait_for(Duration::from_secs(30), || said.borrow_mut().take())
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_question_shows_and_a_press_answers_it() {
    let pc = Pc::new();
    let dialogs = Dialogs::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let (first, second) = (answer_of(question(TAB)), answer_of(question(TAB)));
    dialogs.press("confirm", "ok", json!({}));
    assert_eq!(wait_answer(&first), Some(true));
    assert_eq!(*second.borrow(), None, "one at a time");
    dialogs.press("confirm", "cancel", json!({}));
    assert_eq!(wait_answer(&second), Some(false));
    assert!(ask::on_screen("main").is_none());
    assert_eq!(questions(), Vec::<String>::new(), "no Windows box");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_closed_tab_answers_no() {
    let pc = Pc::new();
    let _dialogs = Dialogs::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let said = answer_of(question(TAB));
    assert!(wait_for(Duration::from_secs(30), || ask::on_screen("main")).is_some());
    close(TAB);
    assert_eq!(wait_answer(&said), Some(false));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_without_its_page_windows_asks() {
    let pc = Pc::new();
    let _dialogs = Dialogs::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    ui(|u| u.url = None); // Ducky's own server isn't known
    person_presses(true);
    let said = answer_of(question(TAB));
    assert_eq!(wait_answer(&said), Some(true));
    assert_eq!(questions(), ["Remove Duck?"]);
    assert!(ask::broken());
}
