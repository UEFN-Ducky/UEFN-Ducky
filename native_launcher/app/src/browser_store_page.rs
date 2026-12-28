//! The Chrome Web Store's own "Add to Chrome" adds the extension to the Browser, after Ducky's
//! question: the engine's installer never opens.
//!
//! The store's page adds through functions only it has (`chrome.webstorePrivate`,
//! `chrome.management`). [`SCRIPT`] takes their place; where the engine doesn't let it, it catches
//! the press on the button. It speaks by going to `ducky-store:add/<id>`, which never loads
//! ([`asked`]), and hears back through [`say`]. The page is told about the extension in its address
//! and no other.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, DOMContentLoadedEventHandler, DownloadStartingEventHandler,
    ExecuteScriptCompletedHandler, SourceChangedEventHandler,
};
use windows::core::{Interface, HSTRING};

use super::ask::{self, Ask};
use super::{crx, extensions, later, lock, read_pwstr, url_parts, with};

const HOST: &str = "chromewebstore.google.com";
/// What the script goes to when the person pressed the store's button.
const WORD: &str = "ducky-store:";
/// Where the store's files come from.
const FILES: &str = "https://clients2.google.com/service/update2/crx";
const STILL_LOCKED: &str = "Your logins are locked. Unlock them first.";

/// Fixed text: what it knows of the person's extensions, [`say`] tells it.
const SCRIPT: &str = r#"(()=>{
if(top!==window||location.origin!=='https://chromewebstore.google.com')return;
const is={},waiting={},asked={},heard={};
const here=()=>location.pathname.split('/').filter((p)=>/^[a-p]{32}$/.test(p)).pop()||'';
const go=(what,id)=>new Promise((done)=>{(asked[id]=asked[id]||[]).push(done);location.href='ducky-store:'+what+'/'+id});
const status=(id)=>{
  if(id in is)return Promise.resolve(is[id]);
  if(id!==here())return Promise.resolve('installable');
  return new Promise((done)=>{(waiting[id]=waiting[id]||[]).push(done);setTimeout(()=>done('installable'),3000)});
};
const info=(id)=>({id,name:'',shortName:'',description:'',version:'',enabled:is[id]==='enabled',mayDisable:true,mayEnable:true,
  isApp:false,type:'extension',installType:'normal',offlineEnabled:false,optionsUrl:'',permissions:[],hostPermissions:[]});
const has=(id)=>is[id]==='enabled'||is[id]==='disabled';
const put=(o,name,value)=>{
  try{Object.defineProperty(o,name,{value,writable:true,configurable:true,enumerable:false})}catch{try{o[name]=value}catch{}}
  try{return o[name]===value}catch{return false}
};
const give=(args,answer)=>{const cb=args[args.length-1];if(typeof cb!=='function')return answer;answer.then((v)=>cb(v))};
if(!window.chrome)put(window,'chrome',{});
const part=(name)=>{let o;try{o=chrome[name]}catch{}if(!o){put(chrome,name,{});o=chrome[name]}return o||{}};
const store=part('webstorePrivate'),man=part('management');
const event=(name)=>{const all=heard[name]=new Set();return{addListener:(f)=>{all.add(f)},removeListener:(f)=>{all.delete(f)},hasListener:(f)=>all.has(f),hasListeners:()=>all.size>0}};
const fire=(name,value)=>{for(const f of heard[name]||[])try{f(value)}catch(e){console.error(e)}};
const ours=[
  put(store,'beginInstallWithManifest3',function(details){return give(arguments,go('add',String(details&&details.id)))}),
  put(store,'completeInstall',function(){return give(arguments,Promise.resolve())}),
  put(store,'getExtensionStatus',function(id){return give(arguments,status(id).then((s)=>s==='private'?'installable':s))}),
  put(man,'getAll',function(){const id=here();return give(arguments,(id?status(id):Promise.resolve('')).then(()=>has(id)?[info(id)]:[]))}),
  put(man,'get',function(id){return give(arguments,status(id).then(()=>has(id)?info(id):undefined))}),
  put(man,'uninstall',function(id){return give(arguments,go('remove',id).then(()=>undefined))}),
  put(man,'setEnabled',function(id,on){return give(arguments,(on?go('enable',id):Promise.resolve()).then(()=>undefined))}),
].every(Boolean);
for(const name of['onInstalled','onUninstalled','onEnabled','onDisabled'])put(man,name,event(name));

// The store's button, for what its functions can't say. The strip above it ("Switch to Chrome …")
// has an "Install Chrome" button too: that one carries a label of its own.
let mine=null,said='';
const button=()=>{
  if(mine&&mine.isConnected)return mine;
  const shown=(b)=>!b.closest('header,[role=banner],a')&&!b.getAttribute('aria-label')&&b.getClientRects().length>0&&/chrome|edge/i.test(b.innerText);
  return mine=[...document.querySelectorAll('button')].find(shown)||null;
};
const label=()=>{
  const s=is[here()],words={private:'Not in private windows',enabled:'Remove from the Browser',disabled:'Enable',installable:said}[s];
  if(!words||(ours&&s!=='private'))return;
  const b=button();
  if(!b||b.innerText.trim()===words)return;
  const texts=document.createTreeWalker(b,NodeFilter.SHOW_TEXT,(n)=>n.data.trim()?NodeFilter.FILTER_ACCEPT:NodeFilter.FILTER_SKIP);
  const first=texts.nextNode();
  if(first){said=said||first.data;first.data=words}
};
setInterval(label,1000);
if(!ours)addEventListener('click',(e)=>{
  const id=here(),at=e.composedPath()[0],b=at&&at.closest&&at.closest('button');
  if(!e.isTrusted||!id||!b||b!==button())return;
  e.preventDefault();e.stopImmediatePropagation();
  go({enabled:'remove',disabled:'enable'}[is[id]]||'add',id);
},true);

put(window,'__duckyStore',(what,id,word)=>{
  if(what==='is'){
    const was=is[id];
    is[id]=word;
    (waiting[id]||[]).forEach((done)=>done(word));
    delete waiting[id];
    if(was===undefined||was===word)return label();
    if(word==='installable')fire('onUninstalled',id);
    else if(word==='disabled')fire('onDisabled',info(id));
    else if(was==='disabled')fire('onEnabled',info(id));
    else if(word==='enabled')fire('onInstalled',info(id));
    return label();
  }
  const all=asked[id]||[];
  delete asked[id];
  all.forEach((done)=>done(word));
});
})()"#;

#[cfg(test)]
thread_local! {
    /// The page as the engine gives it: for looking at what it has (`browser_store_page_live.rs`).
    pub(super) static UNTOUCHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What the person pressed on the store's page.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
    Add,
    Remove,
    Enable,
}

/// The extension whose page of the store `url` is.
fn id_in(url: &str) -> Option<String> {
    let (scheme, host, port) = url_parts(url)?;
    (scheme == "https" && host == HOST && port == 443).then(|| crx::id_of(url)).flatten()
}

fn is_store(url: &str) -> bool {
    url_parts(url).is_some_and(|(scheme, host, port)| scheme == "https" && host == HOST && port == 443)
}

/// `uri` as a word of [`SCRIPT`].
fn word_in(uri: &str) -> Option<(Press, &str)> {
    let (what, id) = uri.strip_prefix(WORD)?.split_once('/')?;
    let press = match what {
        "add" => Press::Add,
        "remove" => Press::Remove,
        "enable" => Press::Enable,
        _ => return None,
    };
    crx::is_id(id).then_some((press, id))
}

/// `uri` counts when the person pressed something on the store's page of that very extension.
fn counts(here: &str, uri: &str, pressed: bool) -> Option<(Press, String)> {
    let (press, id) = word_in(uri).filter(|_| pressed)?;
    (id_in(here).as_deref() == Some(id)).then(|| (press, id.to_string()))
}

/// An extension's file.
fn is_package(uri: &str) -> bool {
    let path = uri.split(['?', '#']).next().unwrap_or_default();
    path == FILES || path.to_ascii_lowercase().ends_with(".crx")
}

/// The outcome of an action as `webstorePrivate` words it: "" when it is done.
fn word_for(outcome: &Value) -> &'static str {
    match outcome["error"].as_str() {
        _ if outcome["ok"] == json!(true) => "",
        Some("cancelled") => "user_cancelled",
        _ => "install_error",
    }
}

/// One call of the script. `id` is an extension's id, the rest are words of this file.
fn call_of(what: &str, id: &str, word: &str) -> String {
    format!("window.__duckyStore&&window.__duckyStore('{what}','{id}','{word}')")
}

/// How the extension stands in the Browser, in `getExtensionStatus`' words, and "private".
fn status(private: bool, on: Option<bool>) -> &'static str {
    match on {
        _ if private => "private",
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "installable",
    }
}

/// Give the store's page its button.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    #[cfg(test)]
    if UNTOUCHED.get() {
        return Ok(());
    }
    let put_in = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
    webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(SCRIPT), &put_in)?;
    let mut token = Default::default();
    let key = id.to_string();
    let read = DOMContentLoadedEventHandler::create(Box::new(move |_, _| {
        tell(&key, gen);
        Ok(())
    }));
    webview.cast::<ICoreWebView2_2>()?.add_DOMContentLoaded(&read, &mut token)?;
    // From one extension to the next the store loads no new page.
    let key = id.to_string();
    let moved = SourceChangedEventHandler::create(Box::new(move |_, _| {
        tell(&key, gen);
        Ok(())
    }));
    webview.add_SourceChanged(&moved, &mut token)?;
    if let Ok(w4) = webview.cast::<ICoreWebView2_4>() {
        let download = DownloadStartingEventHandler::create(Box::new(move |page: Option<ICoreWebView2>, args: Option<ICoreWebView2DownloadStartingEventArgs>| {
            let (Some(page), Some(a)) = (page, args) else { return Ok(()) };
            let uri = a.DownloadOperation().map(|d| read_pwstr(|p| d.Uri(p))).unwrap_or_default();
            let file = read_pwstr(|p| a.ResultFilePath(p));
            if is_store(&read_pwstr(|p| page.Source(p))) && (is_package(&uri) || is_package(&file)) {
                a.SetCancel(true)?;
                a.SetHandled(true)?;
            }
            Ok(())
        }));
        w4.add_DownloadStarting(&download, &mut token)?;
    }
    Ok(())
}

/// The page wants to go to `uri`: is that a word of the store's button to Ducky (`ducky-store:…`)
/// or a file only the engine's installer wants? True: the pane stays where it is. `pressed`: the
/// person started it.
pub(super) fn asked(id: &str, gen: u64, uri: &str, pressed: bool) -> bool {
    let word = uri.starts_with(WORD);
    if !word && !is_package(uri) {
        return false;
    }
    let here = address(id, gen).unwrap_or_default();
    if !word {
        return is_store(&here);
    }
    let (key, uri) = (id.to_string(), uri.to_string());
    // Not inside the page's own event: a question comes up now.
    later(move || match counts(&here, &uri, pressed) {
        Some((press, ext)) => act(&key, gen, press, ext),
        // The store waits for an answer; nobody else gets one.
        None => {
            if let Some((_, ext)) = word_in(&uri).filter(|_| is_store(&here)) {
                say(&key, gen, &call_of("done", ext, "user_cancelled"));
            }
        }
    });
    true
}

/// Where the pane is at this moment, not what its last event said.
fn address(id: &str, gen: u64) -> Option<String> {
    let page = with(|p| p.live(id, gen).and_then(|x| x.webview.clone()))?;
    Some(read_pwstr(|p| unsafe { page.Source(p) }))
}

/// Do what the person pressed, for the profile of the page. Ducky's own question comes first.
fn act(id: &str, gen: u64, press: Press, ext: String) {
    let Some((private, profile)) = with(|p| p.live(id, gen).map(|x| (x.private, x.profile.clone()))) else { return };
    if private {
        tell(id, gen); // the button says so
        return say(id, gen, &call_of("done", &ext, "user_cancelled"));
    }
    let (key, of) = (id.to_string(), ext.clone());
    let then: extensions::Then = Box::new(move |outcome| over(&key, gen, &of, &outcome));
    if lock::locked() {
        return then(json!({"ok": false, "error": STILL_LOCKED}));
    }
    match press {
        Press::Add => extensions::add(id, &profile, &ext, then),
        Press::Remove => extensions::remove(id, &profile, &ext, then),
        Press::Enable => extensions::set(&profile, &ext, true, then),
    }
}

/// The page hears how it went, the person why it didn't.
fn over(id: &str, gen: u64, ext: &str, outcome: &Value) {
    if address(id, gen).and_then(|here| id_in(&here)).as_deref() != Some(ext) {
        return; // it shows another one by now
    }
    let word = word_for(outcome);
    tell(id, gen);
    say(id, gen, &call_of("done", ext, word));
    if word == "install_error" {
        let why = outcome["error"].as_str().unwrap_or("The extension couldn't be changed.").to_string();
        let fields = json!({"site": "The Browser", "text": why});
        ask::show(Ask { kind: "alert", pane: id.to_string(), fields, plain: why }, |_| ());
    }
}

/// Tell the store's page how the extension in its address stands.
fn tell(id: &str, gen: u64) {
    let Some(ext) = address(id, gen).and_then(|here| id_in(&here)) else { return };
    let Some((private, profile)) = with(|p| p.live(id, gen).map(|x| (x.private, x.profile.clone()))) else { return };
    let on = if private { None } else { extensions::is_on(&profile, &ext) };
    say(id, gen, &call_of("is", &ext, status(private, on)));
}

/// The extensions of `profile` changed: each open page of the store shows it.
pub(super) fn changed(profile: &str) {
    let pages: Vec<(String, u64)> =
        with(|p| p.list.iter().filter(|x| x.ready && !x.private && x.profile == profile).map(|x| (x.id.clone(), x.gen)).collect());
    pages.iter().for_each(|(id, gen)| tell(id, *gen));
}

fn say(id: &str, gen: u64, js: &str) {
    let Some(page) = with(|p| p.live(id, gen).and_then(|x| x.webview.clone())) else { return };
    let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    let _ = unsafe { page.ExecuteScript(&HSTRING::from(js), &done) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "ddkjiahejlhfcafbddmgiahcphecmpfh";
    const OTHER: &str = "cjpalhdlnbpafiamejdnhcphjbkeiagm";

    fn page(id: &str) -> String {
        format!("https://{HOST}/detail/ublock-origin-lite/{id}?hl=de")
    }

    #[test]
    fn a_press_counts_on_the_stores_page_of_that_extension_only() {
        let add = format!("ducky-store:add/{ID}");
        assert_eq!(counts(&page(ID), &add, true), Some((Press::Add, ID.into())));
        assert_eq!(counts(&page(ID), &format!("ducky-store:remove/{ID}"), true), Some((Press::Remove, ID.into())));
        assert_eq!(counts(&page(ID), &format!("ducky-store:enable/{ID}"), true), Some((Press::Enable, ID.into())));
        assert_eq!(counts(&page(ID), &add, false), None, "nobody pressed anything");
        assert_eq!(counts(&page(OTHER), &add, true), None, "another extension's page");
        for elsewhere in [
            format!("https://{HOST}/"),
            format!("http://{HOST}/detail/x/{ID}"),
            format!("https://{HOST}:8443/detail/x/{ID}"),
            format!("https://{HOST}.evil.example/detail/x/{ID}"),
            format!("https://evil.example/detail/x/{ID}"),
            format!("https://evil.example/?https://{HOST}/detail/x/{ID}"),
            format!("https://chrome.google.com/webstore/detail/x/{ID}"),
            String::new(),
        ] {
            assert_eq!(counts(&elsewhere, &add, true), None, "{elsewhere}");
        }
    }

    #[test]
    fn a_strange_word_is_none() {
        for wrong in ["ducky-store:", "ducky-store:add", "ducky-store:add/", "ducky-store:add/x", "ducky-store:steal/", "https://example.com/"] {
            assert_eq!(word_in(wrong), None, "{wrong}");
        }
        assert_eq!(word_in(&format!("ducky-store:add/{ID}');alert(1)//")), None);
        assert_eq!(word_in(&format!("ducky-store:steal/{ID}")), None);
    }

    #[test]
    fn what_the_page_is_told_holds_only_fixed_words_and_the_id() {
        assert_eq!(call_of("is", ID, status(false, Some(true))), format!("window.__duckyStore&&window.__duckyStore('is','{ID}','enabled')"));
        assert_eq!((status(false, Some(false)), status(false, None), status(true, Some(true))), ("disabled", "installable", "private"));
        // The script itself is the same for everybody.
        assert!(SCRIPT.contains(&format!("'https://{HOST}'")) && SCRIPT.contains(&format!("'{WORD}'")));
    }

    #[test]
    fn the_page_hears_the_stores_own_words() {
        assert_eq!(word_for(&json!({"ok": true})), "");
        assert_eq!(word_for(&json!({"ok": false, "error": "cancelled"})), "user_cancelled");
        assert_eq!(word_for(&json!({"ok": false, "error": "It's 'broken'"})), "install_error");
        assert_eq!(word_for(&Value::Null), "install_error");
    }

    #[test]
    fn the_engines_installer_gets_no_file() {
        assert!(is_package("https://clients2.google.com/service/update2/crx?response=redirect&x=id%3D1"));
        assert!(is_package("https://clients2.googleusercontent.com/crx/blobs/a/X_1_0.crx?b=1"));
        assert!(is_package("C:\\Users\\a\\Downloads\\x.CRX"));
        assert!(!is_package("https://example.com/a.crx.html") && !is_package("https://example.com/?a.crx"));
    }
}
