//! Live tests of what a page asks ([`super::dialogs`]): a real WebView2, `--ignored`.

use std::time::Duration;

use serde_json::json;

use super::ask_live::Dialogs;
use super::live::{refused_in, wait_for, Pc, TAB};
use super::{ask, close, navigate, with};

/// A page that runs `script` once it is loaded, and says what came back in its title.
fn asks(script: &str) -> String {
    format!("<!doctype html><title>x</title><script>setTimeout(()=>{{document.title='DONE '+({script})}},50)</script>")
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_confirm_and_prompt_get_what_the_person_answers() {
    let pc = Pc::new();
    let dialogs = Dialogs::new();
    pc.site.set("/confirm", "", &asks("confirm('Sure?')"));
    pc.open(TAB, "/confirm", "keep");
    dialogs.press("confirm", "ok", json!({}));
    assert_eq!(pc.answer(TAB), "DONE true");
    pc.open(TAB, "/", "keep");
    assert_eq!(pc.answer(TAB), "DONE");
    pc.open(TAB, "/confirm", "keep");
    dialogs.press("confirm", "cancel", json!({}));
    assert_eq!(pc.answer(TAB), "DONE false");
    pc.site.set("/prompt", "", &asks("prompt('Your name?','x')"));
    pc.open(TAB, "/prompt", "keep");
    dialogs.press("prompt", "ok", json!({"text": "Duck"}));
    assert_eq!(pc.answer(TAB), "DONE Duck");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_that_asks_in_a_loop_can_be_stopped() {
    let pc = Pc::new();
    let dialogs = Dialogs::new();
    pc.site.set("/loop", "", &asks("(()=>{let n=0;while(n<50&&confirm('Again?'))n++;return n})()"));
    pc.open(TAB, "/loop", "keep");
    dialogs.press("confirm", "ok", json!({}));
    dialogs.press("confirm", "ok", json!({"remember": true}));
    assert_eq!(pc.answer(TAB), "DONE 2", "the third one is answered at once");
    pc.site.set("/forever", "", &asks("(()=>{for(;;)alert('x')})()"));
    pc.open(TAB, "/forever", "keep");
    assert!(wait_for(Duration::from_secs(30), || ask::on_screen("main")).is_some());
    close(TAB);
    assert!(wait_for(Duration::from_secs(5), || ask::on_screen("main").is_none().then_some(())).is_some());
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_off_screen_asks_nobody() {
    let pc = Pc::new();
    let _dialogs = Dialogs::new();
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    pc.site.set("/confirm", "", &asks("confirm('Sure?')"));
    pc.hide(TAB);
    with(|p| p.get(TAB).map(|x| x.title.clear()));
    navigate(TAB, &pc.url("/confirm"));
    pc.hide(TAB); // going somewhere shows the tab
    assert_eq!(pc.answer(TAB), "DONE false");
    assert_eq!(refused_in(TAB), "asking a question");
    assert!(ask::on_screen("main").is_none());
}
