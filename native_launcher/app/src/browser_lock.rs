//! The Browser's Windows Hello lock, on the window's side: whether saved pages may start, the
//! person's unlock, lock, fresh start and forget, and locking again when Ducky lets go.
//!
//! Hello asks only when the person acts in the Browser ([`logins`] `unlock`), never because a
//! page or an agent wants to start: a prompt nobody asked for trains people to say yes, and an
//! agent working while the person is away would hang on it. Until then saved pages wait,
//! [`may_start`] false, and show the locked screen.
//!
//! While the account's folder is open this Ducky owns it ([`claim`]), so nobody else locks it
//! under the browser. With the lock chosen a helper process waits beside it and locks the folder
//! if Ducky is killed.
//!
//! A child of `browser_pane.rs`, which holds the panes. Everything here runs on the window's
//! thread; Hello, waiting and the vault's files run on a thread of their own.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use backend::api::account::vault::{Refused, Sealer};
use backend::api::browser_vault_box::{self as vault_box, State};
use backend::api::browser_vault_guard::{self as vault_guard, Owner};
use backend::store::account::LOCAL;
use serde_json::{json, Value};
use windows::Security::Credentials::KeyCredentialManager;

use super::ask::Ask;
use super::environment::{account_dir, cdp_enabled, wait_free};
use super::{google, guard, let_go, push_state, session, start, with};

/// Another program locking or unlocking the same folder gets this long to finish.
const OWN_WAIT: Duration = Duration::from_secs(20);
/// The browser gets this long to let go of the folder before it is locked or deleted.
const FREE_WAIT: Duration = Duration::from_secs(10);
/// A file in a folder to delete may be in use this long: a virus scanner's look, or the
/// browser's last process.
const IN_USE_WAIT: Duration = Duration::from_secs(5);
/// Less when Ducky ends; what stays open then the helper locks. Not in a test: the helper waits
/// for the end of the test program itself, so a browser slow to close would stay unlocked there.
const END_WAIT: Duration = Duration::from_secs(if cfg!(test) { 30 } else { 3 });

const LOCKED: &str = "Open them with Windows Hello: your face, fingerprint or PIN.";
const LOCKING: &str = "Locking your Browser logins…";
const FORGETTING: &str = "Deleting the Browser's saved data…";
const EMPTYING: &str = "Starting with an empty Browser…";
const STARTING: &str = "The Browser is still starting. Try again in a moment.";
const HELD: &str = "Another UEFN Ducky is still busy with your logins. Try again in a moment.";
const STILL_OPEN: &str = "The Browser didn't close in time, so your logins stay as they were. Try again in a moment.";
const SWITCHED: &str = "You switched Ducky accounts meanwhile. Open the Browser again.";
const BUSY: &str = "Your logins are being locked or unlocked. Try again in a moment.";
const NOT_GONE: &str = "Your logins can still be opened. Unlock them instead.";
const FRESH_ASK: &str = "Start with an empty Browser? The locked logins can't be opened any more.";
const FORGET_ASK: &str = "Sign out of every website and delete the Browser's saved data on this PC?";
const NO_KEY: &str = "Your logins aren't locked when Ducky closes: their Windows Hello key is missing. Set up the lock again.";
const SET_UP: &str = "Set up Windows Hello in Windows Settings, Accounts, Sign-in options.";

#[derive(Default)]
struct Lock {
    /// "" (open), `locked`, `unlocking`, `gone` (Hello was reset), `blocked` (Hello can't be
    /// used now) or `busy` (being locked or deleted).
    state: &'static str,
    /// A sentence for the state.
    why: String,
    /// The account folder `state` is about.
    folder: Option<PathBuf>,
    /// Held while the folder is open: nobody else locks it meanwhile.
    owner: Option<Owner>,
    /// Locks the folder if Ducky is killed, while the lock is chosen.
    helper: Option<Child>,
    /// The lock is chosen, yet closing Ducky wouldn't lock: why.
    cannot: String,
    /// Calls waiting for the unlock under way: one prompt answers them all.
    unlocking: Vec<String>,
    /// Calls waiting for the Hello key being made.
    making: Vec<String>,
}

thread_local! {
    static LOCK: RefCell<Lock> = RefCell::default();
}

fn lock_with<R>(f: impl FnOnce(&mut Lock) -> R) -> R {
    LOCK.with(|l| f(&mut l.borrow_mut()))
}

fn is_about(folder: &Path) -> bool {
    lock_with(|l| l.folder.as_deref() == Some(folder))
}

fn set(state: &'static str, why: &str) {
    lock_with(|l| (l.state, l.why) = (state, why.into()));
}

/// Read the account folder's state, once per folder. A locked file counts whatever the Browser's
/// setting is: someone who turned the lock off still has one until it was opened once.
fn look() {
    let Some(dir) = account_dir().filter(|dir| !is_about(dir)) else { return };
    let locked = matches!(vault_box::state(&dir), State::Locked);
    lock_with(|l| {
        (l.state, l.why) = if locked { ("locked", LOCKED.into()) } else { ("", String::new()) };
        (l.folder, l.owner, l.helper) = (Some(dir.clone()), None, None);
        l.cannot.clear();
    });
    if locked {
        // A lock cut short left files anyone can read: the rest of them goes now.
        std::thread::spawn(move || {
            if let Some(_owner) = vault_guard::own(&dir, OWN_WAIT) {
                vault_box::repair(&dir);
            }
        });
    }
}

// --- what the panes ask -------------------------------------------------------------------

/// May the account's saved pages start now? Never inside `with`. With remote debugging they run
/// in a folder without logins, whatever the lock says.
pub(super) fn may_start() -> bool {
    look();
    cdp_enabled() || lock_with(|l| l.state.is_empty())
}

/// Saved pages wait. Never inside `with`.
pub(super) fn locked() -> bool {
    !may_start()
}

/// The lock's state and its sentence, for every saved page's state.
pub(super) fn state() -> (&'static str, String) {
    lock_with(|l| (l.state, l.why.clone()))
}

/// This Ducky has the account's folder already.
pub(super) fn owns() -> bool {
    lock_with(|l| l.owner.is_some())
}

/// What a browser start found in the folder it is about to open.
pub(super) struct Claim {
    owner: Owner,
    locked: bool,
}

impl Claim {
    /// The folder's logins are readable: nothing in it is sealed.
    pub(super) fn is_open(&self) -> bool {
        !self.locked
    }
}

/// Before the browser opens the account's folder, on a thread: from here on nobody else locks it
/// (a helper that a killed Ducky left might), and what a crash left half done is finished.
/// `wait` runs when somebody has it now. None: they still have it.
pub(super) fn claim(profile: &Path, wait: impl FnOnce()) -> Option<Claim> {
    let owner = vault_guard::own(profile, Duration::ZERO).or_else(|| {
        wait();
        vault_guard::own(profile, OWN_WAIT)
    })?;
    vault_box::repair(profile);
    let locked = matches!(vault_box::state(profile), State::Locked);
    Some(Claim { owner, locked })
}

/// [`claim`]'s answer, on the window's thread. False: the last Ducky locked the folder meanwhile,
/// or another account is signed in.
pub(super) fn claimed(profile: &Path, claim: Claim) -> bool {
    if !is_about(profile) {
        return false;
    }
    if claim.locked {
        set("locked", LOCKED);
        return false;
    }
    lock_with(|l| l.owner = Some(claim.owner));
    watch_over();
    true
}

/// The person's choice, as every saved page brings it.
pub(super) fn chosen_is(on: bool) {
    if with(|p| std::mem::replace(&mut p.lock, on)) != on {
        watch_over();
    }
}

/// The folder is open. With the lock chosen a helper waits for a killed Ducky, and the key is
/// tried now (no prompt): one that is missing is said while the person can still do something.
/// Without it no helper may lock the folder, and an old vault goes.
fn watch_over() {
    let Some(dir) = lock_with(|l| l.folder.clone().filter(|_| l.owner.is_some())) else { return };
    if !with(|p| p.lock) {
        stop_helper();
        lock_with(|l| l.cannot.clear());
        if let Err(why) = vault_box::leave_open(&dir) {
            eprintln!("browser vault stays after the lock was turned off: {why}");
        }
        return;
    }
    lock_with(|l| l.helper = l.helper.take().or_else(|| vault_guard::start_helper(&dir)));
    let wake = super::super::wake_hwnd();
    std::thread::spawn(move || {
        let refused = sealer().and_then(|s| s.encrypt(b"ducky")).err();
        super::super::capture::on_ui_from(wake, move || {
            if is_about(&dir) {
                lock_with(|l| l.cannot = refused.as_ref().map(cannot_words).unwrap_or_default());
            }
        });
    });
}

fn stop_helper() {
    if let Some(mut helper) = lock_with(|l| l.helper.take()) {
        let _ = helper.kill();
    }
}

fn cannot_words(refused: &Refused) -> String {
    match refused {
        Refused::Gone => NO_KEY.into(),
        Refused::Busy => String::new(), // it passes
        other => format!("Your logins aren't locked when Ducky closes. {}", other.words()),
    }
}

/// Closing Ducky locks the logins: what the person may be told.
pub(super) fn will_lock() -> bool {
    with(|p| p.lock) && lock_with(|l| l.state.is_empty() && l.cannot.is_empty())
}

/// Windows shuts down: ask for a moment when open logins are to be locked.
pub(super) fn wants_time() -> bool {
    with(|p| p.lock) && lock_with(|l| l.owner.is_some() && l.state.is_empty())
}

/// Ducky ends and its pages are closed: the open logins are locked when the person chose that.
/// Slow; the last thing this Ducky does with them. A failure leaves them open, never lost.
pub(super) fn end(chosen: bool) {
    let last = lock_with(std::mem::take);
    let Some(folder) = last.folder.filter(|_| chosen && last.state.is_empty()) else { return };
    let sealed = if wait_free(&folder, END_WAIT) { seal(&folder, last.owner) } else { Err(Refused::Failed(STILL_OPEN.into())) };
    if let Err(r) = sealed {
        eprintln!("browser logins left open, not locked: {}", r.words());
    }
}

/// What Windows does when Ducky is killed: its files close, nothing else happens.
#[cfg(test)]
pub(super) fn killed() {
    lock_with(|l| *l = Lock::default());
}

/// Another Ducky account: its folder is read when a page starts in it. The old one's open logins
/// are locked once the browser let go, when that is chosen. The choice goes with the old
/// account's pages; the ones that stay (opened while nobody was signed in) keep it.
pub(super) fn account_changed() {
    let chosen = with(|p| {
        let stays = p.lock && p.list.iter().any(|x| !x.private);
        std::mem::replace(&mut p.lock, stays)
    });
    let (folder, owner, open) = lock_with(|l| {
        let open = l.state.is_empty();
        (l.state, l.helper) = ("", None);
        l.why.clear();
        l.cannot.clear();
        (l.folder.take(), l.owner.take(), open)
    });
    if let (Some(folder), Some(owner), true) = (folder, owner, chosen && open) {
        relock(folder, owner);
    }
    google::tell_all();
}

// --- the actions --------------------------------------------------------------------------

/// `browser_pane_logins(action)`. None: answered later.
pub(super) fn logins(call_id: &str, action: &str) -> Option<Value> {
    look();
    let Some(dir) = account_dir() else { return Some(no(STARTING, "")) };
    match action {
        "state" => status(call_id, dir),
        "unlock" => unlock(call_id, dir),
        "setup" => setup(call_id),
        "lock" => lock(call_id, dir),
        "fresh" => fresh(call_id, dir),
        "forget" => forget(call_id, dir),
        _ => Some(no(&format!("unknown action: '{action}'"), "")),
    }
}

/// A refused action; `state` as the vault stands after it.
fn no(error: &str, state: &str) -> Value {
    json!({"ok": false, "error": error, "vault": vault_word(state, true)})
}

fn status(call_id: &str, dir: PathBuf) -> Option<Value> {
    let (state, why, cannot) = lock_with(|l| (l.state, l.why.clone(), l.cannot.clone()));
    let (account, chosen) = with(|p| (p.account.clone(), p.lock));
    let signed_in = account.is_some_and(|a| a != LOCAL);
    let others = !signed_in && dir.parent().is_some_and(has_account_folders);
    let (vault, why) = if cannot.is_empty() { (vault_word(state, chosen), why) } else { ("none", cannot) };
    let mut answer = json!({
        "ok": true,
        "account": signed_in,
        "others": others,
        "vault": vault,
        "why": why,
        "hello": "",
        "kept": dir.join("EBWebView").is_dir() || !state.is_empty(),
    });
    let (id, wake) = (call_id.to_string(), super::super::wake_hwnd());
    std::thread::spawn(move || {
        answer["hello"] = json!(hello_missing());
        super::super::capture::on_ui_from(wake, move || super::super::answer(&id, Ok(answer)));
    });
    None
}

/// "" when Windows Hello is set up on this PC, else what the person can do. Asks nobody.
fn hello_missing() -> String {
    #[cfg(test)]
    if stand_in::current().is_some() {
        return String::new();
    }
    let ready = KeyCredentialManager::IsSupportedAsync().and_then(|asked| asked.get());
    if ready.unwrap_or(false) { String::new() } else { SET_UP.into() }
}

fn has_account_folders(profiles: &Path) -> bool {
    let list = std::fs::read_dir(profiles).into_iter().flatten().flatten();
    list.into_iter().any(|e| e.file_name().to_string_lossy().starts_with("a_"))
}

fn vault_word(state: &str, chosen: bool) -> &'static str {
    match state {
        "locked" | "unlocking" | "busy" => "locked",
        "gone" => "gone",
        "blocked" => "blocked",
        _ if chosen => "open",
        _ => "none",
    }
}

enum Begin {
    Answer(Value),
    Wait,
    Ask,
}

/// One prompt for any number of calls: a call while Hello asks waits for that answer.
fn begin_unlock(call_id: &str) -> Begin {
    lock_with(|l| match l.state {
        "" => Begin::Answer(json!({"ok": true})),
        "gone" | "busy" => Begin::Answer(no(&l.why, l.state)),
        "unlocking" => {
            l.unlocking.push(call_id.into());
            Begin::Wait
        }
        _ => {
            l.state = "unlocking";
            l.unlocking.push(call_id.into());
            Begin::Ask
        }
    })
}

fn unlock(call_id: &str, dir: PathBuf) -> Option<Value> {
    match begin_unlock(call_id) {
        Begin::Answer(v) => return Some(v),
        Begin::Wait => return None,
        Begin::Ask => {}
    }
    push_saved();
    let (wake, hwnd) = (super::super::wake_hwnd(), main_hwnd());
    std::thread::spawn(move || {
        let opened = open_vault(&dir, hwnd, sealer);
        super::super::capture::on_ui_from(wake, move || unlocked(dir, opened));
    });
    None
}

/// Own the folder, finish what a crash left, then let Hello open it. Hello is not asked for a
/// folder that is open already.
fn open_vault(profile: &Path, hwnd: isize, sealer: impl FnOnce() -> Result<Box<dyn Sealer>, Refused>) -> Result<Owner, Refused> {
    let owner = vault_guard::own(profile, OWN_WAIT).ok_or_else(|| Refused::Failed(HELD.into()))?;
    vault_box::repair(profile);
    if matches!(vault_box::state(profile), State::Open) {
        return Ok(owner);
    }
    vault_box::unlock(profile, hwnd, &*sealer()?)?;
    Ok(owner)
}

fn unlocked(dir: PathBuf, opened: Result<Owner, Refused>) {
    let (res, owner) = match opened {
        Ok(owner) => (Ok(()), Some(owner)),
        Err(r) => (Err(r), None),
    };
    if !is_about(&dir) {
        if let Some(owner) = owner {
            relock(dir, owner);
        }
        return answer_all(lock_with(|l| std::mem::take(&mut l.unlocking)), &no(SWITCHED, "locked"));
    }
    let (ids, value) = settle(&res);
    if owner.is_some() {
        lock_with(|l| l.owner = owner);
        watch_over();
        // Private pages ran in another folder meanwhile.
        with(|p| p.env = None);
        start_saved();
        google::tell_all();
    } else {
        push_saved();
    }
    answer_all(ids, &value);
}

fn answer_all(ids: Vec<String>, value: &Value) {
    for id in ids {
        super::super::answer(&id, Ok(value.clone()));
    }
}

/// The unlock's outcome becomes the state, and the answer for every call that waited.
fn settle(res: &Result<(), Refused>) -> (Vec<String>, Value) {
    let (state, why) = outcome(res);
    set(state, &why);
    let value = match res {
        Ok(()) => json!({"ok": true}),
        Err(r) => refusal(r, state),
    };
    (lock_with(|l| std::mem::take(&mut l.unlocking)), value)
}

fn outcome(res: &Result<(), Refused>) -> (&'static str, String) {
    match res {
        Ok(()) => ("", String::new()),
        Err(r @ Refused::Gone) => ("gone", r.words()),
        Err(r @ Refused::Blocked(_)) => ("blocked", r.words()),
        Err(r) => ("locked", r.words()),
    }
}

fn refusal(r: &Refused, state: &str) -> Value {
    no(&if matches!(r, Refused::Cancelled) { "cancelled".to_string() } else { r.words() }, state)
}

/// Make the Hello key, once, when the person picks the lock. It counts from now on, before the
/// setting is saved and the next page brings it.
fn setup(call_id: &str) -> Option<Value> {
    let first = lock_with(|l| {
        l.making.push(call_id.into());
        l.making.len() == 1
    });
    if !first {
        return None;
    }
    let (wake, hwnd) = (super::super::wake_hwnd(), main_hwnd());
    std::thread::spawn(move || {
        let made = sealer().and_then(|s| s.create(hwnd));
        super::super::capture::on_ui_from(wake, move || {
            let value = match &made {
                Ok(()) => json!({"ok": true}),
                Err(r) => refusal(r, state().0),
            };
            if made.is_ok() {
                with(|p| p.lock = true);
                watch_over();
            }
            answer_all(lock_with(|l| std::mem::take(&mut l.making)), &value);
        });
    });
    None
}

/// The browser is on its way up in the folder: nothing may be locked or deleted under it.
fn starting() -> bool {
    with(|p| p.env_starting)
}

/// Lock now: every page lets go of the folder, then it is sealed; private pages start again.
fn lock(call_id: &str, dir: PathBuf) -> Option<Value> {
    match state() {
        ("", _) if starting() => return Some(no(STARTING, "")),
        ("", _) => {}
        ("busy", why) => return Some(no(&why, "busy")),
        _ => return Some(json!({"ok": true})),
    }
    set("busy", LOCKING);
    push_saved();
    let id = call_id.to_string();
    // The browser forgets the cookies without an end date when it closes: note them first.
    session::note_then(move || {
        let owner = lock_with(|l| l.owner.take());
        let pages = let_go();
        let wake = super::super::wake_hwnd();
        std::thread::spawn(move || {
            let sealed = if wait_free(&dir, FREE_WAIT) { seal(&dir, owner) } else { Err(Refused::Failed(STILL_OPEN.into())) };
            super::super::capture::on_ui_from(wake, move || {
                let value = match &sealed {
                    Ok(()) => json!({"ok": true}),
                    Err(r) => no(&r.words(), ""),
                };
                if is_about(&dir) {
                    if sealed.is_ok() { set("locked", LOCKED) } else { set("", "") }
                    for (page, private) in pages {
                        if private || sealed.is_err() {
                            start(&page);
                        }
                    }
                    push_saved();
                }
                google::tell_all();
                super::super::answer(&id, Ok(value));
            });
        });
    });
    None
}

/// Hello's key is gone: the old logins are set aside and the Browser starts empty. The lock stays
/// chosen, so it gets a new key, which Hello asks about.
fn fresh(call_id: &str, dir: PathBuf) -> Option<Value> {
    if state().0 != "gone" {
        return Some(no(NOT_GONE, state().0));
    }
    let fields = json!({
        "title": "Start with an empty Browser?", "lines": ["The locked logins can't be opened any more."], "ok": "Start empty", "danger": true,
    });
    let id = call_id.to_string();
    guard::ask(Ask { kind: "confirm", pane: String::new(), fields, plain: FRESH_ASK.into() }, move |yes| match fresh_refused(yes, &dir) {
        Some(refused) => super::super::answer(&id, Ok(refused)),
        None => start_empty(id, dir),
    });
    None
}

/// Why the person's answer about [`fresh`] changes nothing: a no, or what came while it was asked.
fn fresh_refused(yes: bool, dir: &Path) -> Option<Value> {
    let was = state().0;
    if !yes {
        return Some(no("cancelled", was));
    }
    (!is_about(dir) || was != "gone").then(|| no(SWITCHED, was))
}

fn start_empty(id: String, dir: PathBuf) {
    set("busy", EMPTYING);
    push_saved();
    let chosen = with(|p| p.lock);
    let (wake, hwnd) = (super::super::wake_hwnd(), main_hwnd());
    std::thread::spawn(move || {
        let emptied = vault_guard::own(&dir, OWN_WAIT).ok_or(HELD.to_string()).and_then(|_owner| vault_box::set_aside(&dir));
        if emptied.is_ok() && chosen {
            let _ = sealer().and_then(|s| s.create(hwnd)); // a no is said by `watch_over`
        }
        super::super::capture::on_ui_from(wake, move || {
            let value = match &emptied {
                Ok(()) => json!({"ok": true}),
                Err(why) => no(why, "gone"),
            };
            if is_about(&dir) {
                if emptied.is_ok() {
                    set("", "");
                    with(|p| p.env = None);
                    start_saved();
                } else {
                    set("gone", &Refused::Gone.words());
                    push_saved();
                }
            }
            google::tell_all();
            super::super::answer(&id, Ok(value));
        });
    });
}

/// Sign out of every website: every page lets go, the account's folder goes, pages start empty.
fn forget(call_id: &str, dir: PathBuf) -> Option<Value> {
    let fields = json!({
        "title": "Delete the Browser's saved data?", "lines": ["You are signed out of every website on this PC."], "ok": "Delete", "danger": true,
    });
    let id = call_id.to_string();
    guard::ask(Ask { kind: "confirm", pane: String::new(), fields, plain: FORGET_ASK.into() }, move |yes| match forget_refused(yes, &dir) {
        Some(refused) => super::super::answer(&id, Ok(refused)),
        None => delete_all(id, dir),
    });
    None
}

/// The same for [`forget`].
fn forget_refused(yes: bool, dir: &Path) -> Option<Value> {
    let was = state().0;
    if !yes {
        return Some(no("cancelled", was));
    }
    if !is_about(dir) || matches!(was, "busy" | "unlocking") {
        return Some(no(BUSY, was));
    }
    starting().then(|| no(STARTING, was))
}

fn delete_all(id: String, dir: PathBuf) {
    let was = state().0;
    set("busy", FORGETTING);
    // Its file is in the folder: a handle kept open would stop the folder from going.
    lock_with(|l| l.owner = None);
    stop_helper();
    let pages = let_go();
    push_saved();
    let wake = super::super::wake_hwnd();
    std::thread::spawn(move || {
        let removed = if wait_free(&dir, FREE_WAIT) { remove_folder(&dir, IN_USE_WAIT) } else { Err(STILL_OPEN.to_string()) };
        super::super::capture::on_ui_from(wake, move || {
            let value = match &removed {
                Ok(()) => json!({"ok": true}),
                Err(why) => no(why, was),
            };
            if is_about(&dir) {
                // Read again at the next start: deleted, or what is left of it.
                lock_with(|l| l.folder = None);
                for (page, _) in pages {
                    start(&page);
                }
            }
            google::tell_all();
            super::super::answer(&id, Ok(value));
        });
    });
}

/// Delete the account's folder, trying again for `wait` while a file in it is in use.
fn remove_folder(dir: &Path, wait: Duration) -> Result<(), String> {
    // Whoever still tidies or locks it finishes first ([`look`]'s thread, a helper): the file that
    // says so is in the folder.
    drop(vault_guard::own(dir, OWN_WAIT).ok_or(HELD)?);
    let end = Instant::now() + wait;
    loop {
        match std::fs::remove_dir_all(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if Instant::now() >= end => return Err(format!("Some of the Browser's data couldn't be deleted: {e}")),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
            Ok(()) => return Ok(()),
        }
    }
}

// --- shared steps -------------------------------------------------------------------------

/// Seal an open folder, owned meanwhile. A folder locked already stays as it is.
fn seal(profile: &Path, owner: Option<Owner>) -> Result<(), Refused> {
    let _owner = match owner {
        Some(owner) => owner,
        None => vault_guard::own(profile, OWN_WAIT).ok_or_else(|| Refused::Failed(HELD.into()))?,
    };
    if matches!(vault_box::state(profile), State::Locked) {
        return Ok(());
    }
    vault_box::lock(profile, &*sealer()?)
}

/// Lock `folder` again once no browser has it open; on a thread.
fn relock(folder: PathBuf, owner: Owner) {
    std::thread::spawn(move || {
        let sealed = if wait_free(&folder, FREE_WAIT) { seal(&folder, Some(owner)) } else { Err(Refused::Failed(STILL_OPEN.into())) };
        if let Err(r) = sealed {
            eprintln!("browser logins left open, not locked: {}", r.words());
        }
    });
}

fn saved_pages(without_control: bool) -> Vec<String> {
    with(|p| p.list.iter().filter(|x| !x.private && (!without_control || x.controller.is_none())).map(|x| x.id.clone()).collect())
}

fn push_saved() {
    for id in saved_pages(false) {
        push_state(&id);
    }
}

fn start_saved() {
    for id in saved_pages(true) {
        push_state(&id);
        start(&id);
    }
}

/// Hello's prompt sits on Ducky's window.
fn main_hwnd() -> isize {
    super::super::window_of("main").map_or(0, |(h, _)| h.0 as isize)
}

fn sealer() -> Result<Box<dyn Sealer>, Refused> {
    #[cfg(test)]
    if let Some(fake) = stand_in::current() {
        return Ok(Box::new(fake));
    }
    backend::api::account::vault::hello()
}

/// A stand-in for Windows Hello in tests: reversible, counts its prompts, can say no.
#[cfg(test)]
pub(super) mod stand_in {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::{Refused, Sealer};

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(crate) enum Mode {
        Yes,
        Cancel,
        Busy,
        Gone,
        Blocked,
    }

    static MODE: Mutex<Option<Mode>> = Mutex::new(None);
    static ASKED: AtomicUsize = AtomicUsize::new(0);

    /// From now on every lock and unlock uses the stand-in, answering as `mode`.
    pub(crate) fn set(mode: Mode) {
        *MODE.lock().unwrap() = Some(mode);
    }

    /// Back to the real Hello, the count at 0.
    pub(crate) fn off() {
        *MODE.lock().unwrap() = None;
        ASKED.store(0, Ordering::SeqCst);
    }

    /// How often the person would have been asked.
    pub(crate) fn asked() -> usize {
        ASKED.load(Ordering::SeqCst)
    }

    pub(super) fn current() -> Option<Fake> {
        MODE.lock().unwrap().map(|mode| Fake { mode, asked: &ASKED })
    }

    pub(crate) struct Fake {
        pub(crate) mode: Mode,
        pub(crate) asked: &'static AtomicUsize,
    }

    impl Fake {
        fn answer(&self) -> Result<(), Refused> {
            match self.mode {
                Mode::Yes => Ok(()),
                Mode::Cancel => Err(Refused::Cancelled),
                Mode::Busy => Err(Refused::Busy),
                Mode::Gone => Err(Refused::Gone),
                Mode::Blocked => Err(Refused::Blocked("Windows Hello can't be used right now.".into())),
            }
        }
    }

    fn flip(data: &[u8]) -> Vec<u8> {
        data.iter().map(|b| b ^ 0xA5).collect()
    }

    impl Sealer for Fake {
        fn create(&self, _hwnd: isize) -> Result<(), Refused> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.answer()
        }

        fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, Refused> {
            // No prompt: a reset key can't seal either.
            match self.mode {
                Mode::Gone => Err(Refused::Gone),
                _ => Ok(flip(data)),
            }
        }

        fn decrypt(&self, data: &[u8], _hwnd: isize) -> Result<Vec<u8>, Refused> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.answer().map(|()| flip(data))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::stand_in::{Fake, Mode};
    use super::*;

    const TOKEN: &[u8] = b"ducky-lock-unit-token-5e1f";

    fn fake(mode: Mode, asked: &'static AtomicUsize) -> impl FnOnce() -> Result<Box<dyn Sealer>, Refused> {
        move || Ok(Box::new(Fake { mode, asked }) as Box<dyn Sealer>)
    }

    fn counter() -> &'static AtomicUsize {
        Box::leak(Box::new(AtomicUsize::new(0)))
    }

    fn cookies(dir: &Path) -> PathBuf {
        dir.join("EBWebView").join("Default").join("Network").join("Cookies")
    }

    /// A profile folder with a login in it.
    fn signed_in_folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-lock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(cookies(&dir).parent().unwrap()).unwrap();
        std::fs::write(cookies(&dir), TOKEN).unwrap();
        dir
    }

    /// The same, locked with the stand-in.
    fn locked_folder(name: &str) -> PathBuf {
        let dir = signed_in_folder(name);
        vault_box::lock(&dir, &Fake { mode: Mode::Yes, asked: counter() }).unwrap();
        assert!(matches!(vault_box::state(&dir), State::Locked));
        assert!(!cookies(&dir).exists());
        dir
    }

    #[test]
    fn a_refused_unlock_leaves_the_folder_locked_and_whole() {
        let dir = locked_folder("refused");
        for (mode, refused) in [
            (Mode::Cancel, "cancelled"),
            (Mode::Busy, "busy"),
            (Mode::Gone, "gone"),
            (Mode::Blocked, "blocked"),
        ] {
            let asked = counter();
            let res = open_vault(&dir, 0, fake(mode, asked));
            let got = match &res {
                Err(Refused::Cancelled) => "cancelled",
                Err(Refused::Busy) => "busy",
                Err(Refused::Gone) => "gone",
                Err(Refused::Blocked(_)) => "blocked",
                _ => "other",
            };
            assert_eq!(got, refused, "{mode:?}");
            assert_eq!(asked.load(Ordering::SeqCst), 1, "{mode:?}");
            drop(res);
            assert!(matches!(vault_box::state(&dir), State::Locked), "{mode:?}");
        }
        let asked = counter();
        let owner = open_vault(&dir, 0, fake(Mode::Yes, asked));
        assert!(owner.is_ok());
        assert!(matches!(vault_box::state(&dir), State::Open));
        assert_eq!(std::fs::read(cookies(&dir)).unwrap(), TOKEN);
        drop(owner);
        // Open already: nobody is asked again.
        let again = counter();
        assert!(open_vault(&dir, 0, fake(Mode::Cancel, again)).is_ok());
        assert_eq!(again.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_folder_is_sealed_only_once() {
        let dir = locked_folder("twice");
        // Sealing again would reach the real Hello: a locked folder never does.
        assert!(seal(&dir, None).is_ok());
        assert!(matches!(vault_box::state(&dir), State::Locked));
        let owner = vault_guard::own(&dir, OWN_WAIT);
        assert!(owner.is_some(), "the seal let go of the folder");
        drop(owner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_refusal_becomes_its_state_and_words() {
        let cases = [
            (Err(Refused::Cancelled), "locked", "cancelled"),
            (Err(Refused::Busy), "locked", ""),
            (Err(Refused::Gone), "gone", ""),
            (Err(Refused::Blocked("not now".into())), "blocked", ""),
            (Err(Refused::Failed("broken".into())), "locked", ""),
        ];
        for (res, state, error) in cases {
            lock_with(|l| l.state = "unlocking");
            let (_, value) = settle(&res);
            let (now, why) = super::state();
            assert_eq!(now, state);
            assert!(!why.is_empty(), "{state} says why");
            assert_eq!(value["ok"], json!(false));
            assert_eq!(value["vault"], json!(state));
            if !error.is_empty() {
                assert_eq!(value["error"], json!(error));
            } else {
                assert_eq!(value["error"], json!(why));
            }
        }
        lock_with(|l| l.state = "unlocking");
        let (_, value) = settle(&Ok(()));
        assert_eq!(value, json!({"ok": true}));
        assert_eq!(super::state(), ("", String::new()));
        assert!(!locked());
    }

    #[test]
    fn two_unlock_calls_at_once_ask_once() {
        lock_with(|l| *l = Lock { state: "locked", why: LOCKED.into(), ..Default::default() });
        assert!(matches!(begin_unlock("a"), Begin::Ask));
        assert!(matches!(begin_unlock("b"), Begin::Wait));
        assert_eq!(super::state().0, "unlocking");
        assert!(locked());
        let (ids, value) = settle(&Err(Refused::Cancelled));
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(value["error"], json!("cancelled"));
        // Asked again after a no: a new prompt.
        assert!(matches!(begin_unlock("c"), Begin::Ask));
        let (ids, _) = settle(&Ok(()));
        assert_eq!(ids, ["c"]);
        assert!(matches!(begin_unlock("d"), Begin::Answer(v) if v == json!({"ok": true})));
    }

    #[test]
    fn a_reset_key_is_never_asked_again() {
        lock_with(|l| *l = Lock { state: "gone", why: "Windows Hello was reset.".into(), ..Default::default() });
        let Begin::Answer(v) = begin_unlock("a") else { panic!("asked") };
        assert_eq!(v, json!({"ok": false, "error": "Windows Hello was reset.", "vault": "gone"}));
        assert!(lock_with(|l| l.unlocking.is_empty()));
    }

    #[test]
    fn nothing_is_unlocked_while_it_is_being_locked_or_deleted() {
        set("busy", FORGETTING);
        let Begin::Answer(v) = begin_unlock("a") else { panic!("asked") };
        assert_eq!(v, json!({"ok": false, "error": FORGETTING, "vault": "locked"}));
    }

    #[test]
    fn the_vault_word_follows_the_state_and_the_choice() {
        assert_eq!(vault_word("unlocking", false), "locked");
        assert_eq!(vault_word("locked", false), "locked");
        assert_eq!(vault_word("gone", false), "gone");
        assert_eq!(vault_word("blocked", true), "blocked");
        assert_eq!(vault_word("busy", true), "locked");
        assert_eq!(vault_word("", true), "open");
        assert_eq!(vault_word("", false), "none");
    }

    /// This thread's lock knows `dir` as the account's folder, as after [`look`].
    fn about(dir: &Path) {
        lock_with(|l| *l = Lock { folder: Some(dir.to_path_buf()), ..Default::default() });
    }

    #[test]
    fn only_a_yes_about_the_same_logins_empties_or_deletes_them() {
        let (dir, other) = (Path::new("a_1"), Path::new("a_2"));
        about(dir);
        set("gone", "Windows Hello was reset.");
        assert_eq!(fresh_refused(false, dir).unwrap()["error"], json!("cancelled"));
        assert_eq!(fresh_refused(true, other).unwrap()["error"], json!(SWITCHED), "another account by now");
        assert_eq!(fresh_refused(true, dir), None);
        set("", "");
        assert_eq!(fresh_refused(true, dir).unwrap()["error"], json!(SWITCHED), "they were opened meanwhile");

        assert_eq!(forget_refused(false, dir).unwrap()["error"], json!("cancelled"));
        assert_eq!(forget_refused(true, other).unwrap()["error"], json!(BUSY));
        assert_eq!(forget_refused(true, dir), None);
        set("unlocking", "");
        assert_eq!(forget_refused(true, dir).unwrap()["error"], json!(BUSY));
        set("", "");
        with(|p| p.env_starting = true);
        assert_eq!(forget_refused(true, dir).unwrap()["error"], json!(STARTING));
        with(|p| p.env_starting = false);
    }

    #[test]
    fn deleting_waits_for_whoever_still_uses_the_folder() {
        use std::os::windows::fs::OpenOptionsExt;
        let alone = |file: PathBuf| std::fs::OpenOptions::new().read(true).share_mode(0).open(file).unwrap();

        let dir = signed_in_folder("delete-owned");
        let owner = vault_guard::own(&dir, Duration::ZERO).unwrap();
        let tidies = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            drop(owner);
        });
        assert_eq!(remove_folder(&dir, IN_USE_WAIT), Ok(()));
        assert!(!dir.exists());
        tidies.join().unwrap();

        let dir = signed_in_folder("delete-scanned");
        let file = alone(cookies(&dir));
        let scans = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            drop(file);
        });
        assert_eq!(remove_folder(&dir, IN_USE_WAIT), Ok(()));
        assert!(!dir.exists());
        scans.join().unwrap();

        let dir = signed_in_folder("delete-held");
        let file = alone(cookies(&dir));
        assert!(remove_folder(&dir, Duration::from_millis(300)).is_err(), "said, not hidden");
        drop(file);
        assert_eq!(remove_folder(&dir, IN_USE_WAIT), Ok(()));
        assert_eq!(remove_folder(&dir, IN_USE_WAIT), Ok(()), "nothing there is fine too");
    }

    #[test]
    fn an_open_folder_is_owned_until_ducky_ends() {
        let dir = signed_in_folder("owned");
        about(&dir);
        assert!(claimed(&dir, claim(&dir, || panic!("nobody has it")).unwrap()));
        assert!(owns() && vault_guard::own(&dir, Duration::ZERO).is_none(), "nobody else locks it meanwhile");
        end(false);
        assert!(vault_guard::own(&dir, Duration::ZERO).is_some());
        assert!(matches!(vault_box::state(&dir), State::Open), "no lock was chosen");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_the_last_ducky_locked_meanwhile_is_never_opened() {
        let dir = locked_folder("meanwhile");
        about(&dir);
        assert!(!claimed(&dir, claim(&dir, || ()).unwrap()));
        assert_eq!((super::state().0, owns()), ("locked", false));
        // Another account signed in while the browser was on its way up.
        let other = signed_in_folder("other-account");
        assert!(!claimed(&other, claim(&other, || ()).unwrap()));
        assert!(!owns());
        let _ = (std::fs::remove_dir_all(&dir), std::fs::remove_dir_all(&other));
    }

    #[test]
    fn a_shutdown_waits_only_for_open_logins_to_lock() {
        let dir = signed_in_folder("shutdown");
        about(&dir);
        with(|p| p.lock = true);
        assert!(!wants_time(), "the Browser never opened");
        lock_with(|l| l.owner = vault_guard::own(&dir, OWN_WAIT));
        assert!(wants_time());
        with(|p| p.lock = false);
        assert!(!wants_time(), "no lock chosen");
        with(|p| p.lock = true);
        set("locked", LOCKED);
        assert!(!wants_time(), "still locked");
        lock_with(|l| l.owner = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lock_that_would_not_lock_is_said() {
        with(|p| p.lock = true);
        assert!(will_lock());
        lock_with(|l| l.cannot = cannot_words(&Refused::Gone));
        assert!(!will_lock());
        assert!(cannot_words(&Refused::Busy).is_empty(), "a busy chip passes");
        assert!(cannot_words(&Refused::Blocked("No PIN.".into())).ends_with("No PIN."));
    }

    #[test]
    fn only_account_folders_count_as_others() {
        let root = std::env::temp_dir().join(format!("ducky-lock-others-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(LOCAL)).unwrap();
        std::fs::create_dir_all(root.join("_remote")).unwrap();
        assert!(!has_account_folders(&root));
        std::fs::create_dir_all(root.join("a_1111111111111111")).unwrap();
        assert!(has_account_folders(&root));
        let _ = std::fs::remove_dir_all(&root);
    }
}
