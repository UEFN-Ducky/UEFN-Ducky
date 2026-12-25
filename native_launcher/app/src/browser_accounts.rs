//! Website logins the person saved for their agents. An agent asks to sign in with one and never
//! gets its password: no answer of this file holds one.
//!
//! The person types a login into Windows' own box ([`prompt`]), so no page script sees it. It is
//! kept sealed for this Windows user, one file per Ducky account. [`sign_in`] opens the login page
//! anew (nothing an agent ran in the page before is still there), fills it in, on that site only,
//! and keeps DevTools away from the page ([`held`]) until the password is off it again.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use backend::api::browser_sites;
use backend::store::seal;
use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;
use windows::core::{w, HSTRING};

use super::ask::Ask;
use super::session::ask;
use super::{guard, normalize_url, not_open, push_state, url_parts, with};

const FOLDER: &str = "browser_accounts";
/// The second secret of the seal: no other sealed Ducky file opens as this one.
const ENTROPY: &[u8] = b"browser-accounts";
const MAX: usize = 100;

const STARTING: &str = "The Browser is still starting. Try again in a moment.";
const HOLD: &str = "Ducky is signing in on this page. Try again in a moment.";
const HTTPS_ONLY: &str = "Give the address of the site's login page. It has to start with https://.";
const NOT_THERE: &str = "That login isn't there any more.";
const UNREADABLE: &str = "The saved logins can't be opened on this PC. Remove them and save them again.";

const TICK: Duration = Duration::from_millis(400);
/// A sign-in that isn't over by then ends; the caller waits a little longer.
const LIMIT: Duration = Duration::from_secs(40);
/// A form that is still there this long after Enter: its button is pressed, then it counts as refused.
const PRESS_AFTER: Duration = Duration::from_secs(3);
const REFUSED_AFTER: Duration = Duration::from_secs(12);
/// Looks in a row without a login form before a page counts as past it.
const CLEAR_LOOKS: u32 = 4;

// --- what is saved --------------------------------------------------------------------------

/// Never `Debug`: it would print the password.
#[derive(Clone, PartialEq)]
struct Account {
    id: String,
    /// The site and everything below it: the password goes nowhere else.
    host: String,
    url: String,
    user: String,
    password: String,
}

impl Account {
    fn from(v: &Value) -> Option<Account> {
        let text = |name: &str| v[name].as_str().map(str::to_string);
        Some(Account { id: text("id")?, host: text("host")?, url: text("url")?, user: text("user")?, password: text("password")? })
    }

    fn sealed_part(&self) -> Value {
        json!({"id": self.id, "host": self.host, "url": self.url, "user": self.user, "password": self.password})
    }

    /// All that anybody is told.
    fn told(&self) -> Value {
        json!({"id": self.id, "site": self.host, "user": self.user})
    }
}

fn file() -> Option<PathBuf> {
    let account = with(|p| p.account.clone())?;
    Some(super::super::app_data().join(FOLDER).join(format!("{account}.bin")))
}

fn read(path: &Path) -> Result<Vec<Account>, String> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("The saved logins can't be read: {e}")),
    };
    let body = seal::unprotect(&raw, Some(ENTROPY)).map_err(|_| UNREADABLE.to_string())?;
    let list: Value = serde_json::from_slice(&body).map_err(|_| UNREADABLE.to_string())?;
    Ok(list.as_array().into_iter().flatten().filter_map(Account::from).collect())
}

fn write(path: &Path, list: &[Account]) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The login couldn't be saved: {e}");
    let body = Value::Array(list.iter().map(Account::sealed_part).collect()).to_string();
    let sealed = seal::protect(body.as_bytes(), Some(ENTROPY)).map_err(|_| "The login couldn't be sealed.".to_string())?;
    std::fs::create_dir_all(path.parent().unwrap_or(path)).map_err(failed)?;
    // Never half a file: a power cut leaves the last whole one.
    let new = path.with_extension("new");
    let mut out = std::fs::File::create(&new).map_err(failed)?;
    out.write_all(&sealed).and_then(|()| out.sync_all()).map_err(failed)?;
    drop(out);
    std::fs::rename(&new, path).map_err(failed)
}

/// (site, login page) of an address the person gave. Https only: anybody on the way could read a
/// password sent without it. Never an account, bank or password page.
fn site_of(address: &str) -> Result<(String, String), String> {
    let url = normalize_url(address);
    let (scheme, host, _) = url_parts(&url).ok_or(HTTPS_ONLY)?;
    if scheme != "https" && !cfg!(test) {
        return Err(HTTPS_ONLY.into());
    }
    let host = browser_sites::bare_host(&host)?;
    if browser_sites::never(&url) {
        return Err("Only you can use this page: it handles accounts, passwords or payments.".into());
    }
    Ok((host, url))
}

// --- what the person does, in the Browser's settings ------------------------------------------

/// `browser_pane_logins("accounts" | "account_add" | "account_remove", arg)`. None: answered later.
pub(super) fn call(call_id: &str, action: &str, arg: &str) -> Option<Value> {
    match action {
        "account_add" => add(call_id, arg),
        "account_remove" => remove(call_id, arg),
        _ => Some(list()),
    }
}

/// `{ok, accounts: [{id, site, user}]}`.
pub(super) fn list() -> Value {
    let Some(path) = file() else { return no(STARTING) };
    match read(&path) {
        Ok(list) => json!({"ok": true, "accounts": list.iter().map(Account::told).collect::<Vec<_>>()}),
        Err(why) => no(&why),
    }
}

fn no(why: &str) -> Value {
    json!({"ok": false, "error": why})
}

fn add(call_id: &str, address: &str) -> Option<Value> {
    let Some(path) = file() else { return Some(no(STARTING)) };
    let (host, url) = match site_of(address) {
        Ok(found) => found,
        Err(why) => return Some(no(&why)),
    };
    let (id, wake) = (call_id.to_string(), super::super::wake_hwnd());
    let owner = super::super::window_of("main").map_or(0, |(h, _)| h.0 as isize);
    #[cfg(test)]
    let typed = tests::typed();
    std::thread::spawn(move || {
        #[cfg(not(test))]
        let typed = prompt(&host, owner);
        #[cfg(test)]
        let _ = owner;
        let answer = match typed {
            None => no("cancelled"),
            Some((user, password)) if user.is_empty() || password.is_empty() => no("Type both the name and the password."),
            Some((user, password)) => save(&path, host, url, user, password).unwrap_or_else(|why| no(&why)),
        };
        super::super::capture::on_ui_from(wake, move || super::super::answer(&id, Ok(answer)));
    });
    None
}

/// The same name on the same site again: its new password takes the old one's place.
fn save(path: &Path, host: String, url: String, user: String, password: String) -> Result<Value, String> {
    let mut list = read(path)?;
    let old = list.iter().position(|a| a.host == host && a.user == user).map(|i| list.remove(i).id);
    if list.len() >= MAX {
        return Err(format!("{MAX} logins are saved already. Remove one first."));
    }
    let made = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let account = Account { id: old.unwrap_or_else(|| format!("{made:x}")), host, url, user, password };
    let told = account.told();
    list.push(account);
    write(path, &list)?;
    Ok(json!({"ok": true, "account": told}))
}

/// Ducky's own dialog asks first: any script in the window can call this. `*`: every login, also of
/// a file that doesn't open any more.
fn remove(call_id: &str, id: &str) -> Option<Value> {
    let Some(path) = file() else { return Some(no(STARTING)) };
    let (which, what) = if id == "*" {
        (None, "Delete every login saved for your duckies?".to_string())
    } else {
        match read(&path).map(|list| list.into_iter().find(|a| a.id == id)) {
            Ok(Some(a)) => {
                let what = format!("Delete the login {} for {}?", a.user, a.host);
                (Some(a.told()), what)
            }
            Ok(None) => return Some(no(NOT_THERE)),
            Err(why) => return Some(no(&why)),
        }
    };
    let fields = json!({"title": what, "lines": ["Your duckies can't sign in with it any more."], "ok": "Delete", "danger": true});
    let call_id = call_id.to_string();
    guard::ask(Ask { kind: "confirm", pane: String::new(), fields, plain: what }, move |yes| {
        super::super::answer(&call_id, Ok(removed(yes, &path, file().as_deref(), which.as_ref())));
    });
    None
}

/// The person answered about `which` login in `path` as it was shown (None: every one). `now`: the
/// file of the account signed in by now.
fn removed(yes: bool, path: &Path, now: Option<&Path>, which: Option<&Value>) -> Value {
    if !yes || now != Some(path) {
        return no("cancelled");
    }
    // Read again: one may have been saved meanwhile.
    let mut list = match read(path) {
        Ok(list) => list,
        Err(why) if which.is_some() => return no(&why),
        Err(_) => Vec::new(),
    };
    let before = list.len();
    list.retain(|a| which.is_some_and(|which| a.told() != *which));
    if which.is_some() && list.len() == before {
        return no(NOT_THERE);
    }
    match write(path, &list) {
        Ok(()) => json!({"ok": true}),
        Err(why) => no(&why),
    }
}

/// Windows' own box for a name and a password. None: closed without them.
#[cfg_attr(test, allow(dead_code))]
fn prompt(host: &str, owner: isize) -> Option<(String, String)> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Security::Credentials::{
        CredUIPromptForWindowsCredentialsW, CredUnPackAuthenticationBufferW, CREDUIWIN_GENERIC, CREDUI_INFOW, CRED_PACK_FLAGS,
    };
    use windows::Win32::System::Com::CoTaskMemFree;

    let title = HSTRING::from("UEFN Ducky");
    let text = HSTRING::from(format!("The login for {host}. Your duckies can sign in with it there, and never see the password."));
    let info = CREDUI_INFOW {
        cbSize: std::mem::size_of::<CREDUI_INFOW>() as u32,
        hwndParent: HWND(owner as *mut _),
        pszMessageText: PCWSTR(text.as_ptr()),
        pszCaptionText: PCWSTR(title.as_ptr()),
        ..Default::default()
    };
    let (mut package, mut packed, mut size) = (0u32, std::ptr::null_mut(), 0u32);
    let (mut user, mut domain, mut password) = ([0u16; 514], [0u16; 338], [0u16; 514]);
    let (mut user_len, mut domain_len, mut password_len) = (user.len() as u32, domain.len() as u32, password.len() as u32);
    let opened = unsafe {
        if CredUIPromptForWindowsCredentialsW(Some(&info), 0, &mut package, None, 0, &mut packed, &mut size, None, CREDUIWIN_GENERIC) != 0 {
            return None;
        }
        let opened = CredUnPackAuthenticationBufferW(
            CRED_PACK_FLAGS(0),
            packed,
            size,
            Some(PWSTR(user.as_mut_ptr())),
            &mut user_len,
            Some(PWSTR(domain.as_mut_ptr())),
            Some(&mut domain_len),
            Some(PWSTR(password.as_mut_ptr())),
            &mut password_len,
        );
        std::ptr::write_bytes(packed.cast::<u8>(), 0, size as usize);
        CoTaskMemFree(Some(packed));
        opened
    };
    let words = |buf: &[u16]| String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(buf.len())]);
    let typed = (words(&user), words(&domain), words(&password));
    password.fill(0);
    opened.ok()?;
    let (user, domain, password) = typed;
    let user = if domain.is_empty() { user } else { format!("{domain}\\{user}") };
    Some((user.trim().to_string(), password))
}

// --- signing in ---------------------------------------------------------------------------------

/// Finds the login form, on the account's own site only. Sites build theirs in shadow roots too.
const FORM: &str = r#"
const H=HOST,h=location.hostname.toLowerCase();
const mine=SECURE&&(h===H||h.endsWith('.'+H));
const all=(root,out)=>{for(const e of root.querySelectorAll('*')){if(e.tagName==='INPUT')out.push(e);if(e.shadowRoot)all(e.shadowRoot,out)}return out};
const shown=(e)=>{const r=e.getBoundingClientRect(),s=getComputedStyle(e);return r.width>1&&r.height>1&&s.visibility!=='hidden'&&s.display!=='none'&&!e.disabled&&!e.readOnly};
const names=(e)=>[e.name,e.id,e.autocomplete].join(' ').toLowerCase();
const inputs=all(document,[]).filter(shown);
const codes=inputs.filter((e)=>/one-time|otp|2fa|totp|verif|challenge|security.?code|passcode/.test(names(e)));
const pws=inputs.filter((e)=>e.type==='password'&&!codes.includes(e));
const pw=pws[0]||null;
const texts=inputs.filter((e)=>/^(text|email|tel|)$/.test(e.type)&&!codes.includes(e)&&(!pw||e.form===pw.form));
const named=texts.filter((e)=>/user|mail|login|identifier|session_key|account|phone/.test(names(e)));
const user=named[0]||(pw?texts[texts.length-1]:null)||null;
const signup=pws.length>1||(!!pw&&/new-password/.test(names(pw)));
"#;

const LOOK: &str = r#"return {mine,host:h,user:!!user,pass:!!pw,code:codes.length>0,signup}"#;

/// A form without a method would put what is in it into the address.
const FILL: &str = r#"
if(!mine||signup)return {ok:false};
const put=(e,v)=>{e.focus();Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(e,v);
e.dispatchEvent(new InputEvent('input',{bubbles:true,composed:true,inputType:'insertText'}));e.dispatchEvent(new Event('change',{bubbles:true}))};
if(user&&user.value!==USER)put(user,USER);
if(PASS!==null){if(!pw)return {ok:false};if(pw.form)pw.form.method='post';put(pw,PASS)}
return {ok:!!(user||pw)}"#;

const PRESS: &str = r#"
const form=(pw||user||{}).form,words=/^(log ?in|sign ?in|next|continue|submit)$/i;
const all2=[...(form||document).querySelectorAll('button,input[type=submit],[role=button]')].filter(shown);
const b=all2.find((e)=>words.test((e.innerText||e.value||'').trim()))||(form&&all2.find((e)=>e.type==='submit'));
if(mine&&b)b.click();
return {ok:!!b}"#;

/// Takes the password off the page. `left`: it is still somewhere on it.
const WIPE: &str = r#"
for(const e of all(document,[]))if(e.value===PASS){Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(e,'');
e.dispatchEvent(new InputEvent('input',{bubbles:true,composed:true}))}
const has=(s)=>String(s||'').includes(PASS);
return {ok:true,left:all(document,[]).some((e)=>e.value===PASS)||has(document.documentElement.innerText)||has(decodeURIComponent(location.href))}"#;

fn script(host: &str, body: &str) -> String {
    let secure = if cfg!(test) { "true" } else { "location.protocol==='https:'" };
    format!("(()=>{{{}{body}}})()", FORM.replace("HOST", &json!(host).to_string()).replace("SECURE", secure))
}

fn filling(a: &Account, with_password: bool) -> String {
    let password = if with_password { json!(a.password) } else { Value::Null };
    // The values last: neither can hold a word the other line replaces.
    let body = format!("const USER={},PASS={password};{FILL}", json!(a.user));
    script(&a.host, &body)
}

fn wiping(a: &Account) -> String {
    script(&a.host, &format!("const PASS={};{WIPE}", json!(a.password)))
}

/// What the page showed at one look.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Seen {
    mine: bool,
    user: bool,
    pass: bool,
    code: bool,
    signup: bool,
}

/// What was done so far, and when.
#[derive(Clone, Copy, Debug, Default)]
struct Done {
    user: Option<Duration>,
    pass: Option<Duration>,
    pressed: bool,
    /// Looks in a row that showed no login form.
    clear: u32,
}

#[derive(Debug, PartialEq)]
enum Next {
    Wait,
    FillUser,
    FillBoth,
    Press,
    End(&'static str),
}

/// The next step, `now` since the sign-in began.
fn next(seen: Seen, done: &mut Done, now: Duration) -> Next {
    let since = |at: Option<Duration>| at.map(|at| now.saturating_sub(at));
    done.clear = if seen.user || seen.pass || seen.code { 0 } else { done.clear + 1 };
    if now >= LIMIT {
        return Next::End("timeout");
    }
    if !seen.mine {
        // Sent on to another site: after the password that is where a sign-in may lead.
        return match (done.clear >= CLEAR_LOOKS, done.pass) {
            (_, None) if now > PRESS_AFTER => Next::End("elsewhere"),
            (true, Some(_)) => Next::End("signed_in"),
            _ => Next::Wait,
        };
    }
    if seen.signup && done.pass.is_none() {
        return Next::End("signup");
    }
    if let Some(waited) = since(done.pass) {
        return match seen {
            Seen { code: true, .. } => Next::End("needs_code"),
            // It wants a new password: never press that form's button.
            Seen { signup: true, .. } => if waited > PRESS_AFTER { Next::End("asks_more") } else { Next::Wait },
            Seen { pass: true, .. } if waited > REFUSED_AFTER => Next::End("refused"),
            Seen { pass: true, .. } if waited > PRESS_AFTER && !done.pressed => {
                done.pressed = true;
                Next::Press
            }
            _ if done.clear >= CLEAR_LOOKS => Next::End("signed_in"),
            // The password box went and the page asks for something else.
            Seen { pass: false, user: true, .. } if waited > REFUSED_AFTER => Next::End("asks_more"),
            _ => Next::Wait,
        };
    }
    if seen.pass {
        (done.pass, done.pressed) = (Some(now), false);
        return Next::FillBoth;
    }
    if let Some(waited) = since(done.user) {
        return match seen {
            Seen { code: true, .. } => Next::End("needs_code"),
            _ if waited > REFUSED_AFTER => Next::End("asks_more"),
            Seen { user: true, .. } if waited > PRESS_AFTER && !done.pressed => {
                done.pressed = true;
                Next::Press
            }
            _ => Next::Wait,
        };
    }
    if seen.user {
        done.user = Some(now);
        return Next::FillUser;
    }
    if now > REFUSED_AFTER { Next::End("no_form") } else { Next::Wait }
}

struct Job {
    call: String,
    pane: String,
    gen: u64,
    account: Account,
    began: Instant,
    /// The login page was asked for; before that an empty one, so it always loads anew.
    opened: bool,
    done: Done,
    /// How it ended, once it did.
    how: &'static str,
    /// Tries to take the password off a page that didn't answer.
    wipes: u32,
}

/// The pane is being signed in to: nobody else reads or uses it.
pub(super) fn held(pane: &str) -> Option<Value> {
    with(|p| p.get(pane).is_some_and(|x| x.signing)).then(|| no(HOLD))
}

/// `browser_pane_command(pane, "sign_in", id)`. None: answered when it is over.
pub(super) fn sign_in(call_id: &str, pane: &str, id: &str) -> Option<Value> {
    let Some(path) = file() else { return Some(no(STARTING)) };
    let account = match read(&path) {
        Ok(list) => list.into_iter().find(|a| a.id == id),
        Err(why) => return Some(no(&why)),
    };
    let Some(account) = account else { return Some(no("No such saved login.")) };
    if let Some(busy) = held(pane) {
        return Some(busy);
    }
    let begun = with(|p| {
        let x = p.get(pane).filter(|x| x.ready)?;
        (x.signing, x.loading) = (true, true);
        Some((x.gen, x.webview.clone()?))
    });
    let Some((gen, page)) = begun else { return Some(not_open()) };
    super::draw_behind(pane, LIMIT.as_secs_f64() + 10.0);
    if unsafe { page.Navigate(w!("about:blank")) }.is_err() {
        release(pane);
        return Some(not_open());
    }
    ask(&page, "Emulation.setFocusEmulationEnabled", json!({"enabled": true}), |_| ());
    wait(Job { call: call_id.into(), pane: pane.into(), gen, account, began: Instant::now(), opened: false, done: Done::default(), how: "", wipes: 0 }, step);
    None
}

fn release(pane: &str) {
    with(|p| p.get(pane).map(|x| x.signing = false));
    push_state(pane);
}

/// Go on with `job` a moment later.
fn wait(job: Job, then: fn(Job)) {
    let wake = super::super::wake_hwnd();
    std::thread::spawn(move || {
        std::thread::sleep(TICK);
        super::super::capture::on_ui_from(wake, move || then(job));
    });
}

/// The job's page, while it is the one the job began with.
fn page_of(job: &Job) -> Option<(ICoreWebView2, bool, String)> {
    with(|p| p.live(&job.pane, job.gen).and_then(|x| Some((x.webview.clone()?, x.loading, x.url.clone()))))
}

/// Run `js` in the page; `then` gets what it returned, None while the page changes.
fn run(page: &ICoreWebView2, js: String, then: impl FnOnce(Option<Value>) + 'static) {
    let call = json!({"expression": js, "returnByValue": true, "userGesture": true});
    ask(page, "Runtime.evaluate", call, move |reply| then(reply.map(|r| r["result"]["value"].clone()).filter(Value::is_object)));
}

fn gone(job: Job) {
    release(&job.pane);
    super::super::answer(&job.call, Ok(no("The page was closed before the sign-in was over.")));
}

fn step(mut job: Job) {
    let Some((page, loading, url)) = page_of(&job) else { return gone(job) };
    if !job.opened {
        if (!loading && url.starts_with("about:blank")) || job.began.elapsed() > PRESS_AFTER * 3 {
            job.opened = true;
            job.began = Instant::now();
            with(|p| p.get(&job.pane).map(|x| x.loading = true));
            let _ = unsafe { page.Navigate(&HSTRING::from(job.account.url.as_str())) };
        }
        return wait(job, step);
    }
    // Some pages never stop loading; the empty one is still up until the site answered.
    if url.starts_with("about:") && job.began.elapsed() < LIMIT {
        return wait(job, step);
    }
    run(&page.clone(), script(&job.account.host, LOOK), move |found| {
        let Some(found) = found.filter(|_| job.began.elapsed() < LIMIT) else {
            return if job.began.elapsed() < LIMIT { wait(job, step) } else { finish(job, "timeout") };
        };
        let yes = |name: &str| found[name] == json!(true);
        let seen = Seen { mine: yes("mine"), user: yes("user"), pass: yes("pass"), code: yes("code"), signup: yes("signup") };
        match next(seen, &mut job.done, job.began.elapsed()) {
            Next::Wait => wait(job, step),
            Next::End(how) => finish(job, how),
            Next::Press => run(&page, script(&job.account.host, PRESS), move |_| wait(job, step)),
            what => {
                let fill = filling(&job.account, what == Next::FillBoth);
                let on = page.clone();
                run(&page, fill, move |filled| {
                    if filled.is_some_and(|f| f["ok"] == json!(true)) {
                        let key = |kind: &str| json!({"type": kind, "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": if kind == "keyDown" { "\r" } else { "" }});
                        ask(&on, "Input.dispatchKeyEvent", key("keyDown"), |_| ());
                        ask(&on, "Input.dispatchKeyEvent", key("keyUp"), |_| ());
                    }
                    wait(job, step);
                });
            }
        }
    });
}

/// The password leaves the page, then agents may use it again. A page it can't be taken off, or
/// that doesn't answer, is closed to an empty one.
fn finish(mut job: Job, how: &'static str) {
    job.how = how;
    wipe(job);
}

fn wipe(mut job: Job) {
    let Some((page, ..)) = page_of(&job) else { return gone(job) };
    run(&page.clone(), wiping(&job.account), move |wiped| {
        match wiped {
            Some(w) if w["left"] == json!(false) => return over(job),
            // Between two pages: ask the next one.
            None if job.wipes < 5 => {
                job.wipes += 1;
                return wait(job, wipe);
            }
            _ => (),
        }
        with(|p| p.get(&job.pane).map(|x| x.loading = true));
        let _ = unsafe { page.Navigate(w!("about:blank")) };
        wait(job, emptied);
    });
}

fn emptied(job: Job) {
    match page_of(&job) {
        None => gone(job),
        Some((_, false, url)) if url.starts_with("about:blank") => over(job),
        Some(_) => wait(job, emptied),
    }
}

fn over(job: Job) {
    let how = job.how;
    if let Some((page, ..)) = page_of(&job) {
        ask(&page, "Emulation.setFocusEmulationEnabled", json!({"enabled": false}), |_| ());
    }
    release(&job.pane);
    let (site, user) = (&job.account.host, &job.account.user);
    let mut answer = json!({"ok": how == "signed_in", "result": how, "site": site, "user": user});
    let why = match how {
        "signed_in" => String::new(),
        "needs_code" => format!("{site} asks for a code. The person types it in the Browser tab."),
        "refused" => format!("{site} didn't take this login. The person can save it again in the Browser's settings."),
        "asks_more" => format!("{site} asks something more before it signs in. Look at the page, and leave it to the person."),
        "signup" => format!("{site} shows a page to make an account or change a password, not one to sign in."),
        "elsewhere" => format!("The login page led away from {site}, so nothing was typed."),
        "no_form" => format!("{site} shows no login form. It may be signed in already: look at the page."),
        _ => format!("The sign-in on {site} took too long."),
    };
    if !why.is_empty() {
        answer["error"] = json!(why);
    }
    super::super::answer(&job.call, Ok(answer));
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::RefCell;

    use super::*;

    thread_local! {
        static TYPED: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
    }

    /// What the person types into Windows' box from now on (None: they close it).
    pub(crate) fn person_types(login: Option<(&str, &str)>) {
        TYPED.set(login.map(|(user, password)| (user.into(), password.into())));
    }

    pub(super) fn typed() -> Option<(String, String)> {
        TYPED.with(|t| t.borrow().clone())
    }

    const PASSWORD: &str = "hunter2-do-not-show";

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-accounts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_saved_login_is_sealed_and_no_answer_holds_its_password() {
        let dir = folder("seal");
        let path = dir.join("a.bin");
        let first = save(&path, "x.com".into(), "https://x.com/login".into(), "ducky".into(), PASSWORD.into()).unwrap();
        assert!(!first.to_string().contains(PASSWORD));
        assert!(!String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains(PASSWORD));
        // The same name again changes the password and keeps the id.
        let again = save(&path, "x.com".into(), "https://x.com/login".into(), "ducky".into(), "new".into()).unwrap();
        assert_eq!(first["account"]["id"], again["account"]["id"]);
        let list = read(&path).unwrap();
        assert_eq!((list.len(), list[0].password.as_str()), (1, "new"));
        std::fs::write(&path, b"broken").unwrap();
        assert!(read(&path).is_err(), "never read as no logins: the next save would delete them");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_yes_of_the_same_account_deletes_a_login() {
        let dir = folder("remove");
        let (path, other) = (dir.join("a.bin"), dir.join("b.bin"));
        let mut told = Vec::new();
        for site in ["x.com", "y.com", "z.com"] {
            told.push(save(&path, site.into(), format!("https://{site}/"), "ducky".into(), PASSWORD.into()).unwrap()["account"].clone());
        }
        let left = || read(&path).unwrap().len();
        let first = Some(&told[0]);
        assert_eq!((removed(false, &path, Some(&path), first), left()), (no("cancelled"), 3));
        assert_eq!((removed(true, &path, Some(&other), first), left()), (no("cancelled"), 3), "someone else signed in");
        assert_eq!((removed(true, &path, None, None), left()), (no("cancelled"), 3));
        assert_eq!((removed(true, &path, Some(&path), first), left()), (json!({"ok": true}), 2));
        assert_eq!((removed(true, &path, Some(&path), first), left()), (no(NOT_THERE), 2), "gone meanwhile");
        assert_eq!((removed(true, &path, Some(&path), None), left()), (json!({"ok": true}), 0));
        // One that doesn't open: only all of it can go.
        std::fs::write(&path, b"broken").unwrap();
        assert_eq!(removed(true, &path, Some(&path), first), no(UNREADABLE));
        assert_eq!((removed(true, &path, Some(&path), None), left()), (json!({"ok": true}), 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_login_belongs_to_one_site_agents_may_use() {
        assert_eq!(site_of("www.linkedin.com/login").unwrap(), ("linkedin.com".into(), "https://www.linkedin.com/login".into()));
        for wrong in ["", "x", "https://localhost/login", "https://accounts.google.com/", "https://github.com/login", "https://www.paypal.com/signin"] {
            assert!(site_of(wrong).is_err(), "{wrong}");
        }
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn name_and_password_on_two_pages() {
        let mut done = Done::default();
        let page = Seen { mine: true, ..Seen::default() };
        assert_eq!(next(page, &mut done, secs(0)), Next::Wait);
        assert_eq!(next(Seen { user: true, ..page }, &mut done, secs(1)), Next::FillUser);
        assert_eq!(next(Seen { user: true, ..page }, &mut done, secs(2)), Next::Wait);
        assert_eq!(next(Seen { user: true, ..page }, &mut done, secs(5)), Next::Press, "Enter did nothing");
        assert_eq!(next(Seen { pass: true, ..page }, &mut done, secs(6)), Next::FillBoth);
        for _ in 1..CLEAR_LOOKS {
            assert_eq!(next(page, &mut done, secs(7)), Next::Wait);
        }
        assert_eq!(next(page, &mut done, secs(8)), Next::End("signed_in"));
    }

    #[test]
    fn a_sign_in_that_does_not_go_through_says_why() {
        let page = Seen { mine: true, ..Seen::default() };
        let sent = || Done { pass: Some(secs(1)), pressed: true, ..Done::default() };
        assert_eq!(next(Seen { pass: true, ..page }, &mut sent(), secs(14)), Next::End("refused"));
        assert_eq!(next(Seen { code: true, ..page }, &mut sent(), secs(3)), Next::End("needs_code"));
        assert_eq!(next(Seen { user: true, ..page }, &mut Done { user: Some(secs(1)), ..Done::default() }, secs(14)), Next::End("asks_more"));
        assert_eq!(next(Seen { pass: true, signup: true, ..page }, &mut Done::default(), secs(1)), Next::End("signup"));
        let new_password = Seen { pass: true, signup: true, ..page };
        let mut unpressed = Done { pass: Some(secs(1)), ..Done::default() };
        assert_eq!(next(new_password, &mut unpressed, secs(2)), Next::Wait);
        assert_eq!(next(new_password, &mut unpressed, secs(5)), Next::End("asks_more"));
        assert_eq!(next(page, &mut Done::default(), secs(13)), Next::End("no_form"));
        assert_eq!(next(Seen { pass: true, ..Seen::default() }, &mut Done::default(), secs(4)), Next::End("elsewhere"));
        assert_eq!(next(page, &mut Done::default(), LIMIT), Next::End("timeout"));
    }
}
