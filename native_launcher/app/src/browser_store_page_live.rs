//! Live tests of the store's button ([`super::store_page`]): a real WebView2 and the internet,
//! `--ignored`.
//!
//! `cargo test -p ducky-launcher --lib live_store_page -- --ignored --test-threads=1 --nocapture`.

use webview2_com::AddScriptToExecuteOnDocumentCreatedCompletedHandler;

use super::live::*;
use super::*;

/// uBlock Origin Lite.
const ID: &str = "ddkjiahejlhfcafbddmgiahcphecmpfh";
/// The later flag wins: the harness leads every name to this PC, this one leads none.
const INTERNET: &str = r#"--host-resolver-rules="""#;

/// What the page has, looked at before any script of its own.
const LOOK: &str = r#"(()=>{
if(location.host!=='chromewebstore.google.com')return;
const seen=(name)=>{let o;try{o=chrome[name]}catch(e){return String(e)}
  return o?Object.getOwnPropertyNames(o).map((n)=>{const d=Object.getOwnPropertyDescriptor(o,n)||{};
    let put=false;try{const was=o[n],f=()=>{};o[n]=f;put=o[n]===f;o[n]=was}catch{}
    return n+' writable='+d.writable+' configurable='+d.configurable+' put='+put}):typeof o};
window.__seen={first:document.scripts.length===0,state:document.readyState,chrome:Object.getOwnPropertyNames(window.chrome||{}),
  webstorePrivate:seen('webstorePrivate'),management:seen('management')};
})()"#;

fn page() -> ICoreWebView2 {
    wait_for(Duration::from_secs(60), || with(|p| p.get(TAB).and_then(|x| x.webview.clone()))).expect("the page")
}

/// What `js` gives on the page; Null when it says nothing.
fn eval(js: &str) -> Value {
    let said = Rc::new(RefCell::new(None));
    let told = Rc::clone(&said);
    let call = json!({"expression": js, "returnByValue": true, "awaitPromise": true});
    session::ask(&page(), "Runtime.evaluate", call, move |reply| {
        *told.borrow_mut() = Some(reply.map(|r| r["result"]["value"].clone()).unwrap_or_default());
    });
    wait_for(Duration::from_secs(20), || said.borrow_mut().take()).unwrap_or_default()
}

fn until(js: &str) {
    let there = wait_for(Duration::from_secs(60), || (eval(js) == json!(true)).then_some(()));
    assert!(there.is_some(), "never came: {js}");
}

fn link() -> String {
    format!("https://chromewebstore.google.com/detail/ublock-origin-lite/{ID}")
}

/// The store's button, as a person finds it: not "Install Chrome" in the strip above it, which has
/// a label of its own.
const BUTTON: &str = "[...document.querySelectorAll('button')].find(b=>!b.closest('header,[role=banner],a')&&!b.getAttribute('aria-label')&&b.getClientRects().length&&/chrome|edge/i.test(b.innerText))";

/// Google shows a sign-in bubble over the button now and then, which a person closes first: what
/// lies over the button is taken away, or the press lands there.
fn press() {
    session::ask(&page(), "Emulation.setFocusEmulationEnabled", json!({"enabled": true}), |_| ());
    let at = eval(&format!(
        r#"(()=>{{const b={BUTTON},r=b.getBoundingClientRect(),x=r.x+r.width/2,y=r.y+r.height/2;
for(let i=0;i<9;i++){{const top=document.elementFromPoint(x,y);if(!top||b.contains(top)||top.contains(b))break;top.remove()}}
return [x,y]}})()"#
    ));
    for (kind, button) in [("mouseMoved", "none"), ("mousePressed", "left"), ("mouseReleased", "left")] {
        let mouse = json!({"type": kind, "x": at[0], "y": at[1], "button": button, "clickCount": 1});
        session::ask(&page(), "Input.dispatchMouseEvent", mouse, |_| ());
    }
}

/// What the page shows where the button is, for a press nobody heard of.
fn at_the_button() -> Value {
    eval(&format!(
        r#"(()=>{{const b={BUTTON};if(!b)return 'no button';const r=b.getBoundingClientRect(),
top=document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);
return {{button:b.outerHTML.slice(0,600),disabled:b.disabled,at:[r.x,r.y,r.width,r.height],page:[innerWidth,innerHeight],
hit:!!top&&b.contains(top),top:top?top.outerHTML.slice(0,300):'',url:location.href,
add:String(window.chrome&&chrome.webstorePrivate&&chrome.webstorePrivate.beginInstallWithManifest3).slice(0,80)}}}})()"#
    ))
}

/// Not a check of ours: it prints what the engine gives the store's page.
#[test]
#[ignore = "starts a real WebView2 and opens the Chrome Web Store"]
fn live_store_page_facts() {
    store_page::UNTOUCHED.set(true);
    let pc = Pc::with_args(|_| INTERNET.into());
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    let put_in = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe { page().AddScriptToExecuteOnDocumentCreated(&HSTRING::from(LOOK), &put_in) }.unwrap();
    pc.open(TAB, &link(), "keep");
    until("!!window.__seen&&document.readyState==='complete'");
    println!("{:#}", eval("window.__seen"));
    println!("the button: {}", eval(&format!("(({BUTTON})||{{}}).outerHTML")));
    store_page::UNTOUCHED.set(false);
}

#[test]
#[ignore = "starts a real WebView2 and fetches from the Chrome Web Store"]
fn live_store_page_button_adds_and_removes() {
    let pc = Pc::with_args(|_| INTERNET.into());
    pc.open(TAB, &link(), "keep");
    until(&format!("document.readyState==='complete'&&!!{BUTTON}"));
    wait_for(Duration::from_secs(5), || None::<()>); // the store's button works a moment after it shows

    person_presses(false);
    press();
    let asked = wait_for(Duration::from_secs(90), || Some(questions()).filter(|q| !q.is_empty()));
    let asked = asked.unwrap_or_else(|| panic!("no question, WebView2 {}: {:#}", shield::engine(), at_the_button()));
    assert!(asked[0].contains("uBlock Origin Lite"), "{asked:?}");
    assert_eq!(extensions::is_on("", ID), None, "the person said no");
    wait_for(Duration::from_secs(3), || None::<()>); // the store takes the no first

    person_presses(true);
    press();
    assert!(wait_for(Duration::from_secs(90), || extensions::is_on("", ID)).is_some_and(|on| on), "never added");
    until(&format!("chrome.webstorePrivate.getExtensionStatus('{ID}').then(s=>s==='enabled')"));
    assert_eq!(eval("chrome.management.getAll().then(l=>l.map(e=>e.id).join())"), json!(ID));

    // From the page itself, once the press is long over: nobody asked for it.
    wait_for(Duration::from_secs(6), || None::<()>);
    questions();
    eval(&format!("location.href='ducky-store:remove/{ID}'"));
    wait_for(Duration::from_secs(3), || None::<()>);
    assert!(questions().is_empty() && extensions::is_on("", ID) == Some(true));
    person_presses(false);
}

#[test]
#[ignore = "starts a real WebView2 and opens the Chrome Web Store"]
fn live_store_page_says_no_in_a_private_window() {
    let pc = Pc::with_args(|_| INTERNET.into());
    pc.open(TAB, &link(), "private");
    until("[...document.querySelectorAll('button')].some(b=>b.innerText.trim()==='Not in private windows'&&!b.getAttribute('aria-label'))");
    assert!(questions().is_empty());
}
