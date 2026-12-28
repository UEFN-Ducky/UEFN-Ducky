//! The Browser's profiles, as in Chrome: each has its own logins, cookies and extensions, in a
//! folder beside the main one's. Whose a page is says its window's id
//! (`plugin:browser:browser~u<6 of the profile><5 of the window>`), so nobody has to pass it along
//! and a window that a page opens is its opener's. Names, colours, windows and history are the
//! plugin's.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::Interface;

use super::ask::Ask;
use super::environment::profile_dir;
use super::{downloads, extensions, guard, lock, popup, session, with, Going};

/// WebView2's name for one of them, before its six letters. The main one is its own `Default`.
const PREFIX: &str = "ducky-";
const MAIN: &str = "Default";
/// The duckies' own: what the web tools read, and where the person answers a site's "are you
/// human" for them. Named like an added one, so its folder is locked and cleaned up like those.
pub(super) const DUCKS: &str = "ducky-ducks0";
/// The Browser window that shows it. The plugin moves the windows of added profiles (`~u…`) away.
pub(super) const DUCKS_WINDOW: &str = "plugin:browser:browser~duckies";
/// What WebView2 puts before the name for the folder of every profile but its own `Default`.
const NAMED: &str = "WV2Profile_";
/// In the account's folder: removed profiles whose folder is still there, one name per line.
const GONE: &str = "profiles.gone";
const ASK: &str = "Remove this Browser profile? Its logins, cookies and extensions on this PC are deleted.";
const STILL_LOCKED: &str = "Your logins are locked. Unlock them first.";
const STARTING: &str = "The Browser is still starting. Try again in a moment.";

/// The plugin's name for a profile (six small letters or digits, "" for the main one) as this side
/// names it: "" or `ducky-<six>`. None: no name of ours.
pub(super) fn from_arg(id: &str) -> Option<String> {
    let six = id.len() == 6 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if id.is_empty() {
        return Some(String::new());
    }
    six.then(|| format!("{PREFIX}{id}"))
}

/// The profile of a page: "" for the main one, a private window and another plugin's page.
pub(super) fn of(pane_id: &str) -> String {
    if [DUCKS_WINDOW, super::reader::WINDOW].contains(&popup::window_part(pane_id)) {
        return DUCKS.into();
    }
    let window = popup::window_part(pane_id).strip_prefix("plugin:browser:browser~u").unwrap_or_default();
    let ours = window.len() == 11 && window.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if ours { format!("{PREFIX}{}", &window[..6]) } else { String::new() }
}

/// `name` is one of the person's added profiles, as WebView2 names it.
pub(super) fn is_added(name: &str) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|id| !id.is_empty() && from_arg(id).is_some())
}

/// Its folder in the browser's data (`EBWebView`). The vault knows it too (`browser_vault_box.rs`).
pub(super) fn folder(eb: &Path, profile: &str) -> PathBuf {
    if profile.is_empty() { eb.join(MAIN) } else { eb.join(format!("{NAMED}{profile}")) }
}

/// The folders in the browser's data that are profiles: the main one's and those of the added ones.
pub(super) fn folders(eb: &Path) -> Vec<PathBuf> {
    let added = |name: &str| name.strip_prefix(NAMED).is_some_and(is_added);
    let there = std::fs::read_dir(eb).into_iter().flatten().flatten();
    let added = there.filter(|e| added(&e.file_name().to_string_lossy())).map(|e| e.path());
    std::iter::once(folder(eb, "")).chain(added).collect()
}

/// The profiles of the saved pages that are up, each once, with such a page.
pub(super) fn open_ones() -> Vec<(String, ICoreWebView2)> {
    with(|p| {
        let mut out: Vec<(String, ICoreWebView2)> = Vec::new();
        for x in p.list.iter().filter(|x| x.ready && !x.private) {
            if let Some(page) = x.webview.clone().filter(|_| !out.iter().any(|(name, _)| *name == x.profile)) {
                out.push((x.profile.clone(), page));
            }
        }
        out
    })
}

/// `browser_pane_logins(action, arg)` for `profile…`; `arg` is JSON. None: answered later.
pub(super) fn call(call_id: &str, action: &str, arg: &str) -> Option<Value> {
    let arg: Value = serde_json::from_str(arg).unwrap_or_default();
    let profile = from_arg(arg["profile"].as_str().unwrap_or_default()).filter(|p| !p.is_empty());
    match (action, profile) {
        ("profile_remove", Some(profile)) => remove(call_id, profile),
        ("profile_remove", None) => Some(no("This profile can't be removed.")),
        _ => Some(no(&format!("unknown action: '{action}'"))),
    }
}

fn no(error: &str) -> Value {
    json!({"ok": false, "error": error})
}

fn remove(call_id: &str, profile: String) -> Option<Value> {
    if lock::locked() {
        return Some(no(STILL_LOCKED));
    }
    let fields = json!({
        "title": "Remove this Browser profile?", "lines": ["Its logins, cookies and extensions on this PC are deleted."], "ok": "Remove", "danger": true,
    });
    let (id, account) = (call_id.to_string(), with(|p| p.account.clone()));
    guard::ask(Ask { kind: "confirm", pane: String::new(), fields, plain: ASK.into() }, move |yes| {
        super::super::answer(&id, Ok(removed(yes, account.as_deref(), &profile)));
    });
    None
}

/// The person answered. A yes: its pages close and everything it kept goes, at once or when the
/// browser that has its files open has ended. `account`: whose profile it was when they were asked.
fn removed(yes: bool, account: Option<&str>, profile: &str) -> Value {
    if !yes || with(|p| p.account.as_deref() != account) {
        return no("cancelled");
    }
    let Some(dir) = profile_dir().filter(|_| !lock::locked()) else { return no(STARTING) };
    // Noted before anything closes: whatever happens after this, the folder goes.
    if let Err(e) = note_gone(&dir, profile) {
        return no(&format!("The profile couldn't be removed: {e}"));
    }
    let gone = with(|p| p.take(|x| !x.private && x.profile == profile));
    if let Some(page) = gone.iter().find_map(|x| x.webview.clone()) {
        // WebView2 deletes the folder itself when this browser ends.
        let marked = unsafe { page.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile8>()).and_then(|p| p.Delete()) };
        if let Err(e) = marked {
            eprintln!("[browser] profile folder stays until the next start: {}", e.message());
        }
    }
    drop(Going(gone));
    downloads::settle();
    session::forget(profile);
    session::closed(profile);
    extensions::profile_gone(profile);
    if !with(|p| p.env.is_some() || p.env_starting) {
        std::thread::spawn(move || finish_removals(&dir));
    }
    json!({"ok": true})
}

fn note_gone(dir: &Path, profile: &str) -> std::io::Result<()> {
    let list = std::fs::read_to_string(dir.join(GONE)).unwrap_or_default();
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(GONE), format!("{list}{profile}\n"))
}

/// The folders of removed profiles go, while no browser has `dir` open. One that can't go now is
/// tried again before the next start.
pub(super) fn finish_removals(dir: &Path) {
    let Ok(list) = std::fs::read_to_string(dir.join(GONE)) else { return };
    let left: String = list.lines().filter(|name| is_added(name) && !cleared(dir, name)).map(|name| format!("{name}\n")).collect();
    let _ = if left.is_empty() { std::fs::remove_file(dir.join(GONE)) } else { std::fs::write(dir.join(GONE), left) };
}

/// Everything profile `name` kept under `dir` is gone.
fn cleared(dir: &Path, name: &str) -> bool {
    session::forget_in(dir, name);
    let folder = folder(&dir.join("EBWebView"), name);
    let _ = std::fs::remove_dir_all(&folder);
    !folder.exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_says_whose_profile_it_is() {
        assert_eq!(of("plugin:browser:browser~uwork1abc9de::t1"), "ducky-work1a");
        assert_eq!(of("plugin:browser:browser~uwork1abc9de::p0a1b2c3d"), "ducky-work1a", "a window its page opened");
        assert_eq!(of("plugin:browser:browser~uwork1abc9de"), "ducky-work1a");
        for main in [
            "plugin:browser:browser::t1",
            "plugin:browser:browser~ab12cd::t1",
            "plugin:browser:browser~uab12c::t1",
            "plugin:browser:browser~private1a2b3::t1",
            "plugin:browser:browser~uWORK1abc9de::t1",
            "plugin:browser:browser~u../../abc9de::t1",
            "plugin:maps:map~uwork1abc9de::t1",
            "main",
        ] {
            assert_eq!(of(main), "", "{main}");
        }
    }

    #[test]
    fn the_duckies_have_a_profile_of_their_own() {
        assert_eq!(of("plugin:browser:browser~duckies::t1"), DUCKS);
        assert_eq!(of("plugin:browser:browser~duckiesread::r1"), DUCKS);
        assert_eq!(of("plugin:browser:browser~duckie::t1"), "");
        assert_eq!(of("plugin:maps:map~duckies::t1"), "");
        assert!(is_added(DUCKS), "locked with the others");
        let kept = |words: &str| super::super::kept("plugin:browser:browser~duckies::t1", words).private;
        assert!(!kept("keep") && !kept("private"), "the person's answer there has to last");
    }

    #[test]
    fn only_six_small_letters_or_digits_name_a_profile() {
        assert_eq!(from_arg(""), Some(String::new()));
        assert_eq!(from_arg("work1a"), Some("ducky-work1a".into()));
        for bad in ["work1", "work1ab", "Work1a", "../../", "work 1", "ducky-work1a"] {
            assert_eq!(from_arg(bad), None, "{bad}");
        }
        assert!(is_added("ducky-work1a"));
        assert!(!is_added("Default") && !is_added("ducky-") && !is_added("ducky-../../x"));
        assert_eq!(folder(Path::new("eb"), ""), Path::new("eb").join("Default"));
        assert_eq!(folder(Path::new("eb"), "ducky-work1a"), Path::new("eb").join("WV2Profile_ducky-work1a"));
    }

    #[test]
    fn a_removed_profile_goes_before_the_next_start_and_no_other() {
        let dir = std::env::temp_dir().join(format!("ducky-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eb = dir.join("EBWebView");
        let has = |name: &str| folder(&eb, name).join("Network").join("Cookies").is_file();
        for name in ["", "ducky-work1a", "ducky-home22"] {
            std::fs::create_dir_all(folder(&eb, name).join("Network")).unwrap();
            std::fs::write(folder(&eb, name).join("Network").join("Cookies"), "x").unwrap();
        }
        std::fs::create_dir_all(eb.join("WV2Profile_someone")).unwrap();
        assert_eq!(folders(&eb).len(), 3, "only ours");
        finish_removals(&dir); // nothing was removed
        assert!(has("") && has("ducky-work1a") && has("ducky-home22"));
        note_gone(&dir, "ducky-work1a").unwrap();
        // A line somebody else wrote never leads out of the folder or to the main profile.
        std::fs::write(dir.join(GONE), format!("{}Default\n..\nducky-../../x\n", std::fs::read_to_string(dir.join(GONE)).unwrap())).unwrap();
        finish_removals(&dir);
        assert!(has("") && !has("ducky-work1a") && has("ducky-home22"));
        assert!(!dir.join(GONE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_main_profile_and_strange_names_are_never_removed() {
        for arg in ["", "{}", r#"{"profile": ""}"#, r#"{"profile": "Default"}"#, r#"{"profile": "../../x"}"#] {
            assert_eq!(call("t", "profile_remove", arg).unwrap()["ok"], json!(false), "{arg}");
        }
        assert_eq!(call("t", "profile_steal", r#"{"profile": "work1a"}"#).unwrap()["error"], json!("unknown action: 'profile_steal'"));
    }

    #[test]
    fn only_a_yes_of_the_same_account_removes_a_profile() {
        with(|p| p.account = Some("a_2".into()));
        assert_eq!(removed(false, Some("a_2"), "ducky-work1a"), no("cancelled"));
        assert_eq!(removed(true, Some("a_1"), "ducky-work1a"), no("cancelled"), "someone else signed in");
        with(|p| p.account = None);
        assert_eq!(removed(true, Some("a_1"), "ducky-work1a"), no("cancelled"));
    }
}
