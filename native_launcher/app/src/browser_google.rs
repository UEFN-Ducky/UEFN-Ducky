//! Which Google account is signed in, for the Browser's menu: its name, address and picture.
//! Nothing of it goes to agents or other plugins: [`tell_all`] says only that it changed.
//!
//! Whether somebody is signed in, the cookies say (their names, never a value). Who it is, the
//! account button on Google's own pages says, when the person opens one. That is kept sealed beside
//! the logins and goes with them. Only the main profile's.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::Cell;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use backend::api::browser_store;
use backend::store::seal;
use base64::Engine;
use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::NavigationCompletedEventHandler;

use super::environment::profile_dir;
use super::extensions::clean;
use super::{lock, profiles, read_pwstr, session, url_parts, with};

/// In the account's folder, beside the session cookies.
const FILE: &str = "google.bin";
/// The second secret of the seal: no other sealed Ducky file opens as this one.
const ENTROPY: &[u8] = b"browser-google";
/// One of these is there while somebody is signed in.
const COOKIES: &[&str] = &["SID", "__Secure-1PSID"];
/// The largest picture, as a file.
const PICTURE_MAX: usize = 60_000;
const PICTURES: &str = "googleusercontent.com";
/// How big the picture is asked for, in pixels.
const PICTURE_SIZE: &str = "96";
/// Google's bar may come a moment after the page.
const LOOKS: u32 = 3;
const LOOK_AGAIN: Duration = Duration::from_millis(1500);

/// The account button of Google's bar: its label holds name and address.
const READ: &str = r#"(()=>{const a=document.querySelector('a[href*="SignOutOptions"]');if(!a)return null;
const i=a.querySelector('img');return{label:a.getAttribute('aria-label')||'',picture:i?(i.currentSrc||i.src||''):''}})()"#;

/// Who is signed in, as last seen on a page of Google's.
#[derive(Clone, Debug, Default, PartialEq)]
struct Person {
    name: String,
    email: String,
    /// Where the picture is, and the picture as a data URL ("" without one).
    link: String,
    picture: String,
}

thread_local! {
    /// Counts up when the account goes: what was being fetched for it is not kept any more.
    static GONE: Cell<u32> = const { Cell::new(0) };
}

impl Person {
    fn read(dir: &Path) -> Option<Person> {
        let raw = std::fs::read(dir.join(FILE)).ok()?;
        let body: Value = serde_json::from_slice(&seal::unprotect(&raw, Some(ENTROPY)).ok()?).ok()?;
        let text = |name: &str| body[name].as_str().unwrap_or_default().to_string();
        Some(Person { name: text("name"), email: text("email"), link: text("link"), picture: text("picture") })
    }

    fn write(&self, dir: &Path) -> std::io::Result<()> {
        let body = json!({"name": self.name, "email": self.email, "link": self.link, "picture": self.picture}).to_string();
        let sealed = seal::protect(body.as_bytes(), Some(ENTROPY)).map_err(|_| std::io::Error::other("sealing failed"))?;
        // Never half a file, as in `browser_session.rs`.
        let half = dir.join(format!("{FILE}.new"));
        let mut file = std::fs::File::create(&half)?;
        file.write_all(&sealed)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(half, dir.join(FILE))
    }
}

/// `{ok, signed_in, name, email, picture}`; signed in and never seen on a page of Google's: no name.
fn answer(signed_in: bool, person: Option<Person>) -> Value {
    let person = person.filter(|_| signed_in).unwrap_or_default();
    json!({"ok": true, "signed_in": signed_in, "name": person.name, "email": person.email, "picture": person.picture})
}

/// Name and address in the button's label: "Google Account: Sam Doe\n(sam@example.com)", in the
/// person's language. None: no address in it.
fn who(label: &str) -> Option<(String, String)> {
    let is_address = |word: &str| {
        let (name, host) = word.split_once('@')?;
        (!name.is_empty() && host.contains('.') && !host.contains('@') && word.len() <= 254).then_some(())
    };
    let ends = |c: char| c.is_whitespace() || matches!(c, '(' | ')' | '（' | '）' | '<' | '>');
    let email = label.split(ends).find(|word| is_address(word).is_some())?;
    let before = label.split(email).next().unwrap_or_default();
    // The words before the colon are Google's; without one all of it is the name.
    let name = before.split_once([':', '：']).map_or(before, |(_, name)| name);
    Some((clean(name.trim_end_matches(ends), 100), clean(email, 254)))
}

/// `link` is a picture of Google's people pictures; then where to get it, a bit larger.
fn picture_link(link: &str) -> Option<String> {
    let (scheme, host, port) = url_parts(link)?;
    let theirs = host.strip_suffix(PICTURES).is_some_and(|above| above.is_empty() || above.ends_with('.'));
    if scheme != "https" || port != 443 || !theirs {
        return None;
    }
    // `…=s32-c-mo`: the number is the size.
    let sized = link.rsplit_once("=s").and_then(|(head, tail)| {
        let rest = tail.trim_start_matches(|c: char| c.is_ascii_digit());
        (rest.len() < tail.len()).then(|| format!("{head}=s{PICTURE_SIZE}{rest}"))
    });
    Some(sized.unwrap_or_else(|| link.to_string()))
}

/// `link` is a picture Google shows only to who is signed in: it can't be fetched without cookies.
fn is_signed_in_picture(link: &str) -> bool {
    url_parts(link).is_some_and(|(scheme, host, port)| scheme == "https" && port == 443 && host == "lh3.google.com")
}

/// The picture `link` as `page` has it loaded, as a data URL. `then` gets "" when it has none.
fn read_picture(page: &ICoreWebView2, link: String, then: impl FnOnce(String) + 'static) {
    let on = page.clone();
    session::ask(page, "Page.enable", json!({}), move |_| {
        let page = on.clone();
        session::ask(&on, "Page.getFrameTree", json!({}), move |tree| {
            let frame = tree.map(|t| t["frameTree"]["frame"]["id"].clone()).unwrap_or_default();
            let on = page.clone();
            session::ask(&page, "Page.getResourceContent", json!({"frameId": frame, "url": link}), move |reply| {
                session::ask(&on, "Page.disable", json!({}), |_| {});
                then(reply.and_then(|r| content(&r)).unwrap_or_default());
            });
        });
    });
}

/// The picture in a `Page.getResourceContent` reply.
fn content(reply: &Value) -> Option<String> {
    let text = reply["content"].as_str().filter(|_| reply["base64Encoded"] == true)?;
    data_url(&base64::engine::general_purpose::STANDARD.decode(text).ok()?)
}

/// The picture's bytes as a data URL, when they are one.
fn data_url(bytes: &[u8]) -> Option<String> {
    let kind = match bytes {
        _ if bytes.len() > PICTURE_MAX => return None,
        [0x89, b'P', b'N', b'G', ..] => "png",
        [0xff, 0xd8, 0xff, ..] => "jpeg",
        [b'G', b'I', b'F', b'8', ..] => "gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "webp",
        _ => return None,
    };
    Some(format!("data:image/{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// On a thread: fetched without cookies. "" when it can't be had.
fn fetch(link: &str) -> String {
    match browser_store::get(link, PICTURE_MAX) {
        Ok((200, bytes)) => data_url(&bytes).unwrap_or_default(),
        _ => String::new(),
    }
}

/// A `google.com` page: "" or which one it is ("www", "myaccount"…).
fn google_page(url: &str) -> Option<String> {
    let (scheme, host, _) = url_parts(url)?;
    let above = host.strip_suffix("google.com").filter(|_| scheme == "https")?;
    (above.is_empty() || above.ends_with('.')).then(|| above.trim_end_matches('.').to_string())
}

/// `list`: a `Network.getCookies` reply for google.com.
fn has_login(list: &Value) -> bool {
    let of_google = |cookie: &Value| cookie["domain"].as_str().is_some_and(|d| d.trim_start_matches('.') == "google.com");
    list["cookies"].as_array().into_iter().flatten().any(|c| of_google(c) && c["name"].as_str().is_some_and(|name| COOKIES.contains(&name)))
}

/// Is somebody signed in, in the profile of `page`? None: the browser doesn't say.
fn ask_cookies(page: &ICoreWebView2, then: impl FnOnce(Option<bool>) + 'static) {
    let of = json!({"urls": ["https://www.google.com/"]});
    session::ask(page, "Network.getCookies", of, move |reply| then(reply.map(|list| has_login(&list))));
}

/// Read it off Google's own pages when the person opens one.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let mains = with(|p| p.live(id, gen).is_some_and(|x| !x.private && x.profile.is_empty()));
    if !mains {
        return Ok(());
    }
    let mut token = Default::default();
    let key = id.to_string();
    let loaded = NavigationCompletedEventHandler::create(Box::new(move |_, _| {
        look(&key, gen, LOOKS);
        Ok(())
    }));
    webview.add_NavigationCompleted(&loaded, &mut token)
}

/// The pane's page and where it is now, while that is one of Google's.
fn here(id: &str, gen: u64) -> Option<(ICoreWebView2, String)> {
    let page = with(|p| p.live(id, gen).and_then(|x| x.webview.clone()))?;
    let which = google_page(&read_pwstr(|p| unsafe { page.Source(p) }))?;
    Some((page, which))
}

/// Look at the page of Google's in the pane: `left` times at most.
fn look(id: &str, gen: u64, left: u32) {
    let Some((page, which)) = here(id, gen).filter(|_| left > 0) else { return };
    let key = id.to_string();
    ask_cookies(&page.clone(), move |signed_in| match signed_in {
        Some(false) => forget(""),
        // There one signs in and out: the page after it says who it is.
        Some(true) if which != "accounts" => {
            let call = json!({"expression": READ, "returnByValue": true});
            session::ask(&page, "Runtime.evaluate", call, move |reply| {
                let found = reply.map(|r| r["result"]["value"].clone()).filter(Value::is_object);
                match found.filter(|_| here(&key, gen).is_some()) {
                    Some(found) => saw(&key, gen, &found),
                    None => look_again(key, gen, left - 1),
                }
            });
        }
        _ => {}
    });
}

fn look_again(id: String, gen: u64, left: u32) {
    if left == 0 {
        return;
    }
    let wake = super::super::wake_hwnd();
    std::thread::spawn(move || {
        std::thread::sleep(LOOK_AGAIN);
        super::super::capture::on_ui_from(wake, move || look(&id, gen, left));
    });
}

/// The account button of the pane's page said this ([`READ`]).
fn saw(id: &str, gen: u64, found: &Value) {
    let text = |name: &str| found[name].as_str().unwrap_or_default();
    let Some((name, email)) = who(text("label")) else { return };
    let Some(dir) = profile_dir().filter(|_| !lock::locked()) else { return };
    let shown = text("picture").to_string();
    let open = picture_link(&shown);
    let link = open.clone().or_else(|| is_signed_in_picture(&shown).then(|| shown.clone())).unwrap_or_default();
    let had = Person::read(&dir).unwrap_or_default();
    let same = (&had.name, &had.email, &had.link) == (&name, &email, &link);
    if same && (link.is_empty() || !had.picture.is_empty()) {
        return;
    }
    let person = Person { name, email, link, picture: String::new() };
    if person.link.is_empty() {
        return keep(&dir, &person);
    }
    let (id, gone, wake) = (id.to_string(), GONE.get(), super::super::wake_hwnd());
    let done = move |person: Person| {
        // Signed out, or another Ducky account, while it was fetched.
        let keeps = move |person: &Person| {
            if GONE.get() == gone && profile_dir().as_ref() == Some(&dir) && !lock::locked() {
                keep(&dir, person);
            }
        };
        match here(&id, gen).filter(|_| person.picture.is_empty()) {
            Some((page, _)) => read_picture(&page, shown, move |picture| keeps(&Person { picture, ..person })),
            None => keeps(&person),
        }
    };
    let Some(open) = open else { return done(person) };
    std::thread::spawn(move || {
        let person = Person { picture: fetch(&open), ..person };
        super::super::capture::on_ui_from(wake, move || done(person));
    });
}

fn keep(dir: &Path, person: &Person) {
    if Person::read(dir).as_ref() == Some(person) {
        return;
    }
    match person.write(dir) {
        Ok(()) => tell_all(),
        Err(e) => eprintln!("[browser] could not keep who is signed in to Google: {e}"),
    }
}

/// `profile` was signed out of its websites.
pub(super) fn forget(profile: &str) {
    if let Some(dir) = profile_dir() {
        forget_in(&dir, profile);
    }
}

/// [`forget`] in the account's folder `dir`.
pub(super) fn forget_in(dir: &Path, profile: &str) {
    if !profile.is_empty() {
        return;
    }
    GONE.set(GONE.get() + 1);
    let _ = std::fs::remove_file(dir.join(format!("{FILE}.new")));
    if std::fs::remove_file(dir.join(FILE)).is_ok() {
        tell_all();
    }
}

/// It may be another account now.
pub(super) fn tell_all() {
    super::tell_windows("browser_account");
}

/// `browser_pane_logins("google")`: `{ok, signed_in, name, email, picture}`. None: answered later,
/// by `call_id`.
pub(super) fn call(call_id: &str, _action: &str, _arg: &str) -> Option<Value> {
    // While the logins are locked nobody is signed in, and nothing says who was.
    let Some(dir) = profile_dir().filter(|_| !lock::locked()) else { return Some(answer(false, None)) };
    let page = profiles::open_ones().into_iter().find_map(|(name, page)| name.is_empty().then_some(page));
    let person = Person::read(&dir);
    // No page to ask: it goes when the cookie does, so it says it too.
    let Some(page) = page else { return Some(answer(person.is_some(), person)) };
    let id = call_id.to_string();
    ask_cookies(&page, move |signed_in| {
        if signed_in == Some(false) {
            forget_in(&dir, "");
        }
        let person = Person::read(&dir);
        super::super::answer(&id, Ok(answer(signed_in.unwrap_or(person.is_some()), person)));
    });
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is(name: &str, email: &str) -> Option<(String, String)> {
        Some((name.into(), email.into()))
    }

    #[test]
    fn the_buttons_label_says_who_it_is() {
        assert_eq!(who("Google Account: Sam Doe  \n(sam@example.com)"), is("Sam Doe", "sam@example.com"));
        assert_eq!(who("Google-Konto: Jörg Müller  \n(joerg@example.com)"), is("Jörg Müller", "joerg@example.com"));
        assert_eq!(who("Compte Google : Léa (lea@example.com)"), is("Léa", "lea@example.com"));
        assert_eq!(who("Google アカウント： 山田（yamada@example.jp）"), is("山田", "yamada@example.jp"));
        assert_eq!(who("Google Account: Sam: the Duck (sam@example.com)"), is("Sam: the Duck", "sam@example.com"));
        assert_eq!(who("Google Account: Sam\u{202e}\u{7} (sam@example.com)"), is("Sam", "sam@example.com"));
        assert_eq!(who("Google Account: (sam@example.com)"), is("", "sam@example.com"));
        for nobody in ["", "Sign in", "Google Account: Sam Doe", "Google Account: @sam"] {
            assert_eq!(who(nobody), None, "{nobody}");
        }
    }

    #[test]
    fn a_picture_comes_only_from_googles_own_place() {
        let larger = "https://lh3.googleusercontent.com/ogw/abc=s96-c-mo";
        assert_eq!(picture_link("https://lh3.googleusercontent.com/ogw/abc=s32-c-mo").as_deref(), Some(larger));
        assert_eq!(picture_link("https://lh3.googleusercontent.com/a/x").as_deref(), Some("https://lh3.googleusercontent.com/a/x"));
        for other in [
            "",
            "data:image/png;base64,AA",
            "http://lh3.googleusercontent.com/a",
            "https://evilgoogleusercontent.com/a",
            "https://googleusercontent.com.evil.example/a",
            "https://googleusercontent.com:8443/a",
        ] {
            assert_eq!(picture_link(other), None, "{other}");
        }
    }

    #[test]
    fn a_picture_only_the_signed_in_see_is_read_off_the_page() {
        assert!(is_signed_in_picture("https://lh3.google.com/u/0/ogw/abc=s32-c-mo"));
        for other in ["", "http://lh3.google.com/a", "https://lh3.google.com.evil.example/a", "https://lh3.google.com:8443/a", "https://www.google.com/a"] {
            assert!(!is_signed_in_picture(other), "{other}");
        }
        let png = json!({"base64Encoded": true, "content": "iVBORw0KGgo="});
        assert_eq!(content(&png).as_deref(), Some("data:image/png;base64,iVBORw0KGgo="));
        for none in [json!({}), json!({"base64Encoded": false, "content": "text"}), json!({"base64Encoded": true, "content": "PHN2Zz4="})] {
            assert_eq!(content(&none), None, "{none}");
        }
    }

    #[test]
    #[ignore = "starts a real WebView2"]
    fn live_the_picture_a_page_shows_is_read_off_it() {
        use super::super::live::{Pc, TAB};
        let pc = Pc::new();
        // Only ASCII bytes: the test's website serves text.
        pc.site.set("/face", "", "GIF89a\u{1}\0\u{1}\0\0\0\0,\0\0\0\0\u{1}\0\u{1}\0\0\u{2}\u{2}L\u{1}\0;");
        pc.site.set("/faces", "", "<!doctype html><title>x</title><img src=/face onload=\"document.title='DONE'\">");
        assert_eq!(pc.page(TAB, "/faces", "keep"), "DONE");
        let page = with(|p| p.get(TAB).and_then(|x| x.webview.clone())).unwrap();
        let read = |link: String| {
            let got = std::rc::Rc::new(std::cell::RefCell::new(None));
            let to = got.clone();
            read_picture(&page, link, move |picture| *to.borrow_mut() = Some(picture));
            super::super::wait_for(Duration::from_secs(10), || got.borrow_mut().take()).unwrap()
        };
        assert!(read(pc.url("/face")).starts_with("data:image/gif;base64,R0lGOD"));
        assert_eq!(read(pc.url("/elsewhere")), "");
    }

    #[test]
    fn only_a_small_picture_is_handed_on() {
        assert_eq!(data_url(b"\x89PNG\r\n\x1a\n").as_deref(), Some("data:image/png;base64,iVBORw0KGgo="));
        assert!(data_url(b"\xff\xd8\xff\xe0").unwrap().starts_with("data:image/jpeg;"));
        assert!(data_url(b"RIFF\0\0\0\0WEBPVP8 ").unwrap().starts_with("data:image/webp;"));
        assert_eq!(data_url(b"<svg onload=alert(1)>"), None);
        assert_eq!(data_url(&[b"\x89PNG".as_slice(), &[0; PICTURE_MAX]].concat()), None);
    }

    #[test]
    fn googles_cookies_say_whether_somebody_is_signed_in() {
        let list = |name: &str, domain: &str| json!({"cookies": [{"name": "NID", "domain": ".google.com"}, {"name": name, "domain": domain}]});
        assert!(has_login(&list("SID", ".google.com")) && has_login(&list("__Secure-1PSID", ".google.com")));
        assert!(!has_login(&list("CONSENT", ".google.com")) && !has_login(&list("SID", ".example.com")));
        assert!(!has_login(&json!({})));
    }

    #[test]
    fn only_google_com_is_looked_at() {
        assert_eq!(google_page("https://www.google.com/search?q=a").as_deref(), Some("www"));
        assert_eq!(google_page("https://google.com/").as_deref(), Some(""));
        assert_eq!(google_page("https://myaccount.google.com/?hl=de").as_deref(), Some("myaccount"));
        for other in ["http://www.google.com/", "https://notgoogle.com/", "https://google.com.evil.example/", "about:blank"] {
            assert_eq!(google_page(other), None, "{other}");
        }
    }

    #[test]
    fn the_answer_names_nobody_once_signed_out() {
        let sam = Person { name: "Sam Doe".into(), email: "sam@example.com".into(), ..Person::default() };
        let no_picture = json!({"ok": true, "signed_in": true, "name": "Sam Doe", "email": "sam@example.com", "picture": ""});
        assert_eq!(answer(true, Some(sam.clone())), no_picture);
        let nobody = json!({"ok": true, "signed_in": false, "name": "", "email": "", "picture": ""});
        assert_eq!(answer(false, Some(sam)), nobody);
        assert_eq!(answer(true, None)["signed_in"], json!(true), "signed in, and no page of Google's was open yet");
        with(|p| p.account = None);
        assert_eq!(call("t", "google", ""), Some(nobody));
    }

    #[test]
    fn who_it_is_is_sealed_and_goes_with_the_logins() {
        let dir = std::env::temp_dir().join(format!("ducky-google-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Person::read(&dir), None);
        let sam = Person { name: "Sam Doe".into(), email: "sam@example.com".into(), link: "l".into(), picture: "p".into() };
        keep(&dir, &sam);
        assert_eq!(Person::read(&dir), Some(sam));
        assert!(!String::from_utf8_lossy(&std::fs::read(dir.join(FILE)).unwrap()).contains("sam@"));
        assert!(!dir.join("google.bin.new").exists());
        forget_in(&dir, "ducky-work1a");
        assert!(dir.join(FILE).exists(), "another profile's logins went");
        let before = GONE.get();
        forget_in(&dir, "");
        assert!(!dir.join(FILE).exists() && GONE.get() > before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
