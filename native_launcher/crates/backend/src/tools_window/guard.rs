//! UEFN's Verse popups on project open, answered by themselves (`uefn_popups.py`'s
//! `start_popup_guard`): Verse Build Errors, Data Loss Warning and Verse Validation Errors
//! (`popups::known_rule`), so no agent and no workflow waits behind one for a person.
//!
//! It reads the desktop's window list and never calls UEFN. A popup that doesn't look as its
//! rule says is left alone, and looked at again only after a growing pause: each look is a
//! capture. After a press that opened the level past its Verse errors, saving stays off until
//! the level is loaded again (`bridge::save_first`).
//!
//! A call that waits on UEFN also gets the one button of a message box pressed that came up
//! meanwhile ([`press_lone_buttons`]).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::popups::{hwnd_of, is_known, is_lone_button_popup, Row};
use super::sys;
use crate::api::Api;
use crate::store::{events, now};

const POLL: Duration = Duration::from_millis(1500);
const RETRY_MAX: Duration = Duration::from_secs(60);
const KIND: &str = "uefn_popup";

/// The desktop as the guard needs it.
trait Screen {
    /// UEFN's popups up now (the guard's: only those it has a rule for).
    fn popups(&self) -> Vec<Row>;
    /// One of them with its buttons, and its rule (`known`) when its layout matches.
    fn describe(&self, popup: &Row) -> Row;
    fn press(&self, hwnd: i64, n: i64) -> Value;
}

struct Desktop {
    /// Look only while a popup Ducky knows is on screen (read on Windows only).
    #[cfg_attr(not(windows), allow(dead_code))]
    known_only: bool,
}

impl Screen for Desktop {
    fn popups(&self) -> Vec<Row> {
        // Most of the time none is up: the titles say so before anything asks whose windows they are.
        #[cfg(windows)]
        if self.known_only && !super::popups::known_on_screen() {
            return Vec::new();
        }
        popups()
    }
    fn describe(&self, popup: &Row) -> Row {
        sys::describe_uefn_popup(popup).0
    }
    fn press(&self, hwnd: i64, n: i64) -> Value {
        sys::press_uefn_button(hwnd, n, super::live::mark_verse_skip)
    }
}

/// UEFN's windows besides the main editor, up now (blocking: run it in `spawn_blocking`).
pub fn popups() -> Vec<Row> {
    sys::list_uefn_popups()
}

/// `press_lone_button_popups`: press the one button of each UEFN message box that is up and
/// not in `skip` (the person's own); what was pressed. Blocking, one pass at a time.
pub fn press_lone_buttons(skip: &HashSet<i64>) -> Vec<Value> {
    static LOOKS: LazyLock<Mutex<Looks>> = LazyLock::new(Mutex::default);
    let Ok(mut looks) = LOOKS.try_lock() else { return Vec::new() }; // another waiting call is at it
    looks.press_lone(&Desktop { known_only: false }, skip, Instant::now())
}

/// The popups a look or a press did not settle: title, looks so far, when to look again.
#[derive(Default)]
struct Looks(HashMap<i64, (String, u32, Instant)>);

impl Looks {
    /// `hwnd` was looked at a moment ago under this title, and that settled nothing.
    fn waits(&self, hwnd: i64, title: &str, at: Instant) -> bool {
        self.0.get(&hwnd).is_some_and(|(seen, _, next)| seen == title && at < *next)
    }

    /// One pass over UEFN's message boxes with a single button. "Unable to Refresh" [OK] held
    /// an Epic call for its whole 180 s (Oct 16 2026): its button is the one way on.
    fn press_lone(&mut self, screen: &dyn Screen, skip: &HashSet<i64>, at: Instant) -> Vec<Value> {
        let up = screen.popups();
        self.0.retain(|hwnd, _| up.iter().any(|popup| hwnd_of(popup) == *hwnd));
        let mut done = Vec::new();
        for popup in up {
            let (hwnd, title) = (hwnd_of(&popup), popup.get("title").and_then(Value::as_str).unwrap_or_default().trim().to_lowercase());
            // `[true]`: does the window alone already say no? Then it is not even captured.
            if skip.contains(&hwnd) || !is_lone_button_popup(&popup, &[true]) || self.waits(hwnd, &title, at) {
                continue;
            }
            let info = screen.describe(&popup);
            let buttons: Vec<bool> = info.get("buttons").and_then(Value::as_array).into_iter().flatten().map(|button| button["primary"] == true).collect();
            if !is_lone_button_popup(&popup, &buttons) {
                self.back_off(hwnd, &title, at);
                continue;
            }
            let mut result = screen.press(hwnd, 1);
            if result["closed"] != true {
                self.back_off(hwnd, &title, at);
            }
            result["label"] = json!("its only button");
            done.push(result);
        }
        done
    }

    fn back_off(&mut self, hwnd: i64, title: &str, at: Instant) {
        let tries = self.0.get(&hwnd).filter(|seen| seen.0 == title).map_or(1, |seen| seen.1 + 1);
        self.0.insert(hwnd, (title.to_string(), tries, at + RETRY_MAX.min(POLL * 2u32.pow(tries.min(10)))));
    }

    /// `answer_known_popups`: press the rule's button on every known popup up. One pass; what
    /// it did, or why it left one alone.
    fn answer(&mut self, screen: &dyn Screen, at: Instant) -> Vec<Value> {
        let up = screen.popups();
        self.0.retain(|hwnd, _| up.iter().any(|popup| hwnd_of(popup) == *hwnd));
        let mut done = Vec::new();
        for popup in up {
            let shown = popup.get("title").and_then(Value::as_str).unwrap_or_default().to_string();
            let (hwnd, title) = (hwnd_of(&popup), shown.trim().to_lowercase());
            if !is_known(&title) || self.waits(hwnd, &title, at) {
                continue;
            }
            let info = Value::Object(screen.describe(&popup));
            let Some(n) = info["known"]["press"].as_i64() else {
                self.back_off(hwnd, &title, at);
                done.push(json!({"title": shown, "skipped": "layout did not match", "buttons": info["buttons"].as_array().map_or(0, Vec::len)}));
                continue;
            };
            let mut result = screen.press(hwnd, n);
            if result["closed"] != true {
                self.back_off(hwnd, &title, at);
            }
            result["label"] = info["known"]["label"].clone();
            done.push(result);
        }
        done
    }
}

/// `_log_event`: what was pressed or left alone, kept 30 days.
pub(crate) async fn log(api: &Api, event: Value) {
    let said = match event["skipped"].as_str() {
        Some(why) => format!("not pressed ({why})"),
        None => format!("pressed {}", event["label"].as_str().unwrap_or_default()),
    };
    let message = format!("{}: {said}", event["title"].as_str().unwrap_or_default());
    let Ok(store) = api.repos.store().await else { return };
    if events::insert(store, KIND.into(), now(), "popup-guard".into(), message, event).await.is_ok() {
        // A popup that stays up is logged again on each look: bounded.
        let _ = events::trim(store, KIND.into(), now() - 30.0 * 86400.0, 500).await;
    }
}

/// Answer them from here on, once per process. UEFN never runs on a Mac.
pub fn start(api: Arc<Api>) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if cfg!(target_os = "macos") || STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let looks = Arc::new(Mutex::new(Looks::default()));
        loop {
            tokio::time::sleep(POLL).await;
            let looks = Arc::clone(&looks);
            let pass = move || looks.lock().unwrap_or_else(PoisonError::into_inner).answer(&Desktop { known_only: true }, Instant::now());
            for event in tokio::task::spawn_blocking(pass).await.unwrap_or_default() {
                log(&api, event).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// `matches`: the popup looks as its rule says; `closes`: a press closes it; `buttons`:
    /// its buttons, true for the blue default.
    struct Fake {
        up: RefCell<Vec<Row>>,
        matches: bool,
        closes: bool,
        buttons: Vec<bool>,
        looks: Cell<usize>,
        pressed: RefCell<Vec<(i64, i64)>>,
    }

    impl Fake {
        fn new(title: &str, matches: bool, closes: bool) -> Fake {
            let popup = json!({"hwnd": 7, "title": title, "dialog": true, "enabled": true, "rect": {"width": 400, "height": 160}}).as_object().cloned().unwrap();
            Fake { up: RefCell::new(vec![popup]), matches, closes, buttons: vec![true], looks: Cell::new(0), pressed: RefCell::default() }
        }
    }

    impl Screen for Fake {
        fn popups(&self) -> Vec<Row> {
            self.up.borrow().clone()
        }
        fn describe(&self, popup: &Row) -> Row {
            self.looks.set(self.looks.get() + 1);
            let mut out = popup.clone();
            out.insert("buttons".into(), self.buttons.iter().map(|primary| json!({"primary": primary})).collect());
            if self.matches {
                out.insert("known".into(), json!({"press": 3, "label": "Skip Rebuild"}));
            }
            out
        }
        fn press(&self, hwnd: i64, n: i64) -> Value {
            self.pressed.borrow_mut().push((hwnd, n));
            if self.closes {
                self.up.borrow_mut().clear();
            }
            json!({"ok": true, "title": "Verse Build Errors", "pressed": n, "closed": self.closes})
        }
    }

    #[test]
    fn a_known_popup_is_answered_once_and_any_other_is_left_alone() {
        let (mut looks, at) = (Looks::default(), Instant::now());
        let verse = Fake::new(" Verse Build Errors", true, true);
        let done = looks.answer(&verse, at);
        assert_eq!((verse.pressed.borrow().as_slice(), &done[0]["label"]), ([(7, 3)].as_slice(), &json!("Skip Rebuild")));
        assert!(looks.answer(&verse, at + POLL).is_empty() && looks.0.is_empty());
        let other = Fake::new("Delete Assets", true, true);
        assert!(looks.answer(&other, at).is_empty());
        assert_eq!((other.looks.get(), other.pressed.borrow().len()), (0, 0), "not even captured");
    }

    #[test]
    fn a_waiting_call_gets_a_lone_button_pressed_never_the_persons_or_a_choice() {
        let (at, none) = (Instant::now(), HashSet::new());
        let press = |screen: &Fake, skip: &HashSet<i64>| Looks::default().press_lone(screen, skip, at).len();
        let message = Fake::new("Unable to Refresh", false, true);
        assert_eq!((press(&message, &none), message.pressed.borrow().as_slice()), (1, [(7, 1)].as_slice()));
        let persons = Fake::new("Message", false, true);
        assert_eq!((press(&persons, &HashSet::from([7])), persons.looks.get()), (0, 0), "up before the call began");
        for title in ["Delete Assets", "Conflicting Changes", "Verse Build Errors", "Publish Island"] {
            let choice = Fake::new(title, false, true);
            assert_eq!((press(&choice, &none), choice.looks.get()), (0, 0), "{title} is a person's or an agent's to answer");
        }
        let two = Fake { buttons: vec![false, true], ..Fake::new("Import Options", false, true) };
        let mut looks = Looks::default();
        assert!(looks.press_lone(&two, &none, at).is_empty() && looks.press_lone(&two, &none, at + POLL).is_empty());
        assert_eq!((two.looks.get(), two.pressed.borrow().len()), (1, 0), "two buttons are a choice, and one look is enough");
    }

    #[test]
    fn one_that_looks_different_or_stays_is_tried_again_after_a_growing_pause() {
        let (mut looks, at) = (Looks::default(), Instant::now());
        let odd = Fake::new("Data Loss Warning", false, false);
        assert_eq!(looks.answer(&odd, at)[0]["skipped"], "layout did not match");
        for second in [1, 2, 3, 4, 5, 6, 7, 8, 9] {
            looks.answer(&odd, at + Duration::from_secs(second));
        }
        assert_eq!((odd.looks.get(), odd.pressed.borrow().len()), (3, 0), "at 0 s, 3 s and 9 s, never pressed");
        let stuck = Fake::new("Verse Build Errors", true, false);
        let mut looks = Looks::default();
        for second in 0..=600 {
            looks.answer(&stuck, at + Duration::from_secs(second));
        }
        assert!((12..=16).contains(&stuck.pressed.borrow().len()), "once a minute in the end: {}", stuck.pressed.borrow().len());
    }
}
