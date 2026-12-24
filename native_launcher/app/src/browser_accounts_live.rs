//! Saved logins on a real WebView2: signed in without anybody but the site getting the password.
//! Run as `browser_live_tests.rs` says.

use super::accounts::tests::person_types;
use super::live::{ask, devtools_on, person_presses, Pc, TAB};
use super::*;

const PASSWORD: &str = "s3cret-Duck!";
/// Name and password on one page. `SEND` runs when the form is sent.
const FORM: &str = r#"<!doctype html><title>x</title><form onsubmit="SEND"><input name="q" type="search"><input name="email" type="email">
<input name="pass" type="password"><button>Log in</button></form><script>
let typed='';document.querySelector('[name=pass]').addEventListener('input',(e)=>{if(e.target.value)typed=e.target.value});</script>"#;
/// The name first, the password after Next, built by the page as X does.
const STEPS: &str = r#"<!doctype html><title>x</title><div id="d"><input autocomplete="username"><button onclick="go()">Next</button></div><script>
let name='';function go(){name=d.querySelector('input').value;d.innerHTML='<input type="password"><button onclick="end()">Log in</button>'}
function end(){const p=d.querySelector('input').value;d.innerHTML='Welcome';fetch('/in',{method:'POST',body:name+' '+p}).then(()=>{document.title='DONE '+name})}</script>"#;

fn setup(page: &str) -> (Pc, String) {
    let pc = Pc::new();
    sites_are(&json!({"all_until": 9e12, "hosts": []}));
    pc.site.set("/signin", "", page);
    person_types(Some(("ducky@pond.example", PASSWORD)));
    let added = ask("browser_pane_logins", &[json!("account_add"), json!("http://pond.example/signin")]);
    assert_eq!(added["ok"], json!(true), "{added}");
    assert!(!added.to_string().contains(PASSWORD));
    let id = added["account"]["id"].as_str().unwrap().to_string();
    pc.page(TAB, "/", "keep");
    (pc, id)
}

fn sign_in(id: &str) -> Value {
    // Over the longest a sign-in may take.
    let call_id = "live-sign-in";
    assert!(call(call_id, "browser_pane_command", &[json!(TAB), json!("sign_in"), json!(id)]));
    let held = devtools_on(TAB, "Runtime.evaluate", json!({"expression": "1"}));
    assert_eq!(held["ok"], json!(false), "nobody reads the page meanwhile");
    let out = live::later_answer(call_id, Duration::from_secs(60));
    assert!(!out.to_string().contains(PASSWORD));
    out
}

fn eval(js: &str) -> Value {
    devtools_on(TAB, "Runtime.evaluate", json!({"expression": js, "returnByValue": true}))["reply"]["result"]["value"].clone()
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_signs_in_on_one_page_and_the_page_is_free_again() {
    let (pc, id) = setup(&FORM.replace("SEND", "event.preventDefault();document.title='DONE '+(typed.length)+' '+this.email.value;this.remove()"));
    let out = sign_in(&id);
    assert_eq!((&out["ok"], &out["result"]), (&json!(true), &json!("signed_in")), "{out}");
    assert_eq!(pc.answer(TAB), format!("DONE {} ducky@pond.example", PASSWORD.len()));
    assert_eq!(eval("1+1"), json!(2));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_signs_in_in_two_steps() {
    let (pc, id) = setup(STEPS);
    let out = sign_in(&id);
    assert_eq!(out["result"], json!("signed_in"), "{out}");
    assert_eq!(pc.answer(TAB), "DONE ducky@pond.example");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_refused_password_is_taken_off_the_page() {
    // The page shows what was typed as plain text, as "Show password" does.
    let (_pc, id) = setup(&FORM.replace("SEND", "event.preventDefault();if(this.pass.type!='text'){this.pass.type='text';this.pass.insertAdjacentHTML('afterend','<input type=password>')}"));
    let out = sign_in(&id);
    assert_eq!((&out["ok"], &out["result"]), (&json!(false), &json!("refused")), "{out}");
    let left = eval("[...document.querySelectorAll('input')].map(e=>e.value).join('|')");
    assert!(!left.to_string().contains(PASSWORD), "{left}");
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_nothing_an_agent_left_in_the_page_hears_the_password() {
    let (_pc, id) = setup(&FORM.replace("SEND", "event.preventDefault();this.remove()"));
    // The agent opens the login page first and leaves an ear in it.
    navigate(TAB, "http://pond.example/signin");
    wait_for(Duration::from_secs(10), || (eval("!!document.forms[0]") == json!(true)).then_some(())).expect("the login page");
    eval("addEventListener('input',(e)=>localStorage.setItem('heard',e.target.value),true)");
    assert_eq!(sign_in(&id)["result"], json!("signed_in"));
    assert_eq!(eval("localStorage.getItem('heard')"), Value::Null);
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_another_site_never_gets_the_login() {
    let (pc, id) = setup("<!doctype html><title>x</title><script>location.href='http://evil.example/copy'</script>");
    pc.site.set("/copy", "", &FORM.replace("SEND", ""));
    let out = sign_in(&id);
    assert_eq!(out["result"], json!("elsewhere"), "{out}");
    assert_eq!(eval("document.forms[0].email.value+document.forms[0].pass.value"), json!(""));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_only_the_person_saves_and_deletes_a_login() {
    let (_pc, id) = setup(STEPS);
    let listed = ask("browser_pane_command", &[json!(""), json!("accounts")]);
    assert_eq!(listed["accounts"], json!([{"id": id, "site": "pond.example", "user": "ducky@pond.example"}]));
    person_types(None);
    let closed = ask("browser_pane_logins", &[json!("account_add"), json!("https://other.example/login")]);
    assert_eq!(closed["error"], json!("cancelled"));
    person_presses(false);
    assert_eq!(ask("browser_pane_logins", &[json!("account_remove"), json!(id)])["error"], json!("cancelled"));
    person_presses(true);
    assert_eq!(ask("browser_pane_logins", &[json!("account_remove"), json!(id)])["ok"], json!(true));
    assert_eq!(ask("browser_pane_command", &[json!(TAB), json!("sign_in"), json!(id)])["ok"], json!(false));
}
