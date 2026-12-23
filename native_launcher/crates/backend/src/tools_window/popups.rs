//! UEFN's popups, other apps' popups and UEFN's Save prompt (`uefn_popups.py`,
//! `app_popups.py`, `uefn_modal._dismiss_win32`): the rules here are pure; the window
//! work below them is Windows only and blocks (run it in `spawn_blocking`). Linux's is in
//! `x11.rs`, on the same rules.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::images::Button;
use crate::sandbox::capture::Picture;

pub type Row = Map<String, Value>;

/// title (lower) → (button count, which to press, where the blue default sits, its label).
const KNOWN_POPUPS: [(&str, usize, usize, Option<usize>, &str); 3] = [
    ("verse build errors", 4, 3, Some(4), "Skip Rebuild"),
    ("data loss warning", 2, 1, None, "Skip Rebuild & Continue"),
    ("verse validation errors", 4, 4, Some(2), "Continue"),
];
pub const MAIN_TITLE: &str = "unreal editor for fortnite";
const LONE_MAX_W: i64 = 1400;
const LONE_MAX_H: i64 = 900;
pub const APP_MIN_SIDE: i64 = 60;

static CONFLICT: LazyLock<Regex> = LazyLock::new(|| Regex::new("conflict|conflit|konflikt").expect("a fixed pattern"));
static LONE_REJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(delete|discard|remove|overwrite|replace|uninstall|quit|exit|close project|publish|upload|private version|purchase|sign in|log in)\b").expect("a fixed pattern")
});
static APP_REJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(delete|discard|remove|overwrite|replace|uninstall|quit|exit|close|save|publish|upload|purchase|buy|sign in|log in|license|activate|subscription|update available)\b").expect("a fixed pattern")
});
static TITLE_REJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(delete|discard|uninstall|quit|exit|export|import|rename|as)\b").expect("a fixed pattern"));
const SAVE_TITLE_HINTS: [&str; 11] = ["save content", "save package", "save packages", "save level", "save map", "save all", "save changes", "unsaved", "checkout", "source control", "dirty package"];
const CONFIRM_EXACT: [&str; 6] = ["save", "save all", "save selected", "yes", "ok", "apply"];
const BUTTON_REJECT: [&str; 9] = ["don't save", "dont save", "do not save", "cancel", "no", "discard", "delete", "abort", "save as"];

/// name → exe names (lower case). Any other exe works too: app="foo.exe".
const APPS: [(&str, &[&str]); 11] = [
    ("aftereffects", &["afterfx.exe"]),
    ("premiere", &["adobe premiere pro.exe"]),
    ("mediaencoder", &["adobe media encoder.exe"]),
    ("photoshop", &["photoshop.exe"]),
    ("illustrator", &["illustrator.exe"]),
    ("blender", &["blender.exe"]),
    ("unity", &["unity.exe"]),
    ("godot", &["godot.exe", "godot_v4.exe", "godot_v4.3-stable_win64.exe", "godot_v4.4-stable_win64.exe"]),
    ("roblox", &["robloxstudiobeta.exe"]),
    ("unreal", &["unrealeditor.exe"]),
    ("uefn", &["unrealeditorfortnite-win64-shipping.exe"]),
];
const ALIASES: [(&str, &str); 7] = [("ae", "aftereffects"), ("after effects", "aftereffects"), ("pr", "premiere"), ("premiere pro", "premiere"), ("ame", "mediaencoder"), ("media encoder", "mediaencoder"), ("ps", "photoshop")];

pub fn is_conflict_title(title: &str) -> bool {
    CONFLICT.is_match(&title.trim().to_lowercase())
}

fn norm_button(text: &str) -> String {
    text.replace(['&', '.'], "").trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `is_save_dialog_title`.
pub fn is_save_dialog_title(title: &str) -> bool {
    let t = title.trim().to_lowercase();
    !t.is_empty() && !TITLE_REJECT.is_match(&t) && SAVE_TITLE_HINTS.iter().any(|h| t.contains(h))
}

/// `is_confirm_button`.
pub fn is_confirm_button(text: &str) -> bool {
    let t = norm_button(text);
    !t.is_empty() && !BUTTON_REJECT.iter().any(|bad| t.contains(bad)) && CONFIRM_EXACT.contains(&t.as_str())
}

/// A popup [`known_rule`] has a rule for, by its title (trimmed, lower case).
pub fn is_known(title: &str) -> bool {
    KNOWN_POPUPS.iter().any(|rule| rule.0 == title)
}

/// `known_rule`: (press, label) for a known popup, only when its layout matches the rule.
pub fn known_rule(title: &str, buttons: &[Button]) -> Option<(usize, &'static str)> {
    let t = title.trim().to_lowercase();
    let &(_, count, press, primary, label) = KNOWN_POPUPS.iter().find(|r| r.0 == t)?;
    if buttons.len() != count {
        return None;
    }
    let lit: Vec<usize> = buttons.iter().enumerate().filter(|(_, b)| b.primary).map(|(i, _)| i + 1).collect();
    match primary {
        Some(at) if lit != [at] => None,
        None if !lit.is_empty() => None,
        _ => Some((press, label)),
    }
}

fn rect_side(popup: &Row, key: &str) -> i64 {
    popup.get("rect").and_then(|r| r.get(key)).and_then(Value::as_i64).unwrap_or(0)
}

fn flag(popup: &Row, key: &str, default: bool) -> bool {
    popup.get(key).map_or(default, |v| v.as_bool().unwrap_or(default))
}

/// `is_lone_button_popup`: a UEFN message box whose only button is the blue default.
pub fn is_lone_button_popup(popup: &Row, buttons: &[bool]) -> bool {
    let title = popup.get("title").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    if !(flag(popup, "blocking", false) || flag(popup, "dialog", false)) || !flag(popup, "enabled", true) {
        return false;
    }
    if title.is_empty() || KNOWN_POPUPS.iter().any(|r| r.0 == title) || is_conflict_title(&title) || LONE_REJECT.is_match(&title) {
        return false;
    }
    if rect_side(popup, "width") > LONE_MAX_W || rect_side(popup, "height") > LONE_MAX_H {
        return false;
    }
    buttons == [true]
}

/// `exe_names`: an app's exe names; every known app's for `""`.
pub fn exe_names(app: &str) -> Vec<String> {
    let key = app.trim().to_lowercase();
    let key = ALIASES.iter().find(|(a, _)| *a == key).map_or(key.clone(), |(_, to)| to.to_string());
    let key = if key == "ai" { "illustrator".to_string() } else { key };
    if let Some((_, names)) = APPS.iter().find(|(name, _)| *name == key) {
        return names.iter().map(|n| n.to_string()).collect();
    }
    if key.ends_with(".exe") {
        return vec![key];
    }
    if key.is_empty() {
        return APPS.iter().flat_map(|(_, names)| names.iter().map(|n| n.to_string())).collect();
    }
    Vec::new()
}

/// `is_lone_ok`: a blocking app message box whose single button is the way on.
pub fn is_lone_ok(popup: &Row, labels: &[String]) -> bool {
    let title = popup.get("title").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    let label = labels.first().map(|l| l.trim().to_lowercase()).unwrap_or_default();
    if !flag(popup, "blocking", false) || !flag(popup, "enabled", true) || labels.len() != 1 {
        return false;
    }
    if title.is_empty() || APP_REJECT.is_match(&title) || APP_REJECT.is_match(&label) {
        return false;
    }
    rect_side(popup, "width") <= LONE_MAX_W && rect_side(popup, "height") <= LONE_MAX_H
}

/// `[left, top, right, bottom]` as a rect row with its width and height.
pub fn rect_row([l, t, r, b]: [i32; 4]) -> Value {
    json!({"left": l, "top": t, "right": r, "bottom": b, "width": r - l, "height": b - t})
}

/// A top-level window of a watched app (`_top_windows`, `_x11_top_windows`).
pub struct Top {
    pub hwnd: i64,
    pub pid: u32,
    pub exe: String,
    pub title: String,
    pub cls: String,
    pub owner: i64,
    pub enabled: bool,
    pub rect: Value,
}

fn area(rect: &Value) -> i64 {
    rect["width"].as_i64().unwrap_or(0) * rect["height"].as_i64().unwrap_or(0)
}

/// `list_popups`' body: each app's windows besides its main one (its biggest unowned one).
pub fn app_popup_rows(tops: &[Top]) -> Vec<Row> {
    let mut by_pid: Vec<(u32, Vec<&Top>)> = Vec::new();
    for t in tops {
        match by_pid.iter_mut().find(|(p, _)| *p == t.pid) {
            Some((_, list)) => list.push(t),
            None => by_pid.push((t.pid, vec![t])),
        }
    }
    let mut out = Vec::new();
    for (_, wins) in by_pid {
        let owners: Vec<&Top> = wins.iter().copied().filter(|w| w.owner == 0).collect();
        let pool = if owners.is_empty() { &wins } else { &owners };
        let mut main = pool[0];
        for w in pool.iter().copied() {
            if area(&w.rect) > area(&main.rect) {
                main = w;
            }
        }
        let blocked = !main.enabled;
        let (mw, mh) = (main.rect["width"].as_i64().unwrap_or(0) as f64, main.rect["height"].as_i64().unwrap_or(0) as f64);
        for w in &wins {
            let (rw, rh) = (w.rect["width"].as_i64().unwrap_or(0), w.rect["height"].as_i64().unwrap_or(0));
            if w.hwnd == main.hwnd || rw < APP_MIN_SIDE || rh < APP_MIN_SIDE {
                continue;
            }
            if rw as f64 >= mw * 0.9 && rh as f64 >= mh * 0.8 {
                continue;
            }
            let row = json!({"hwnd": w.hwnd, "app": w.exe, "title": w.title, "class": w.cls, "rect": w.rect,
                             "blocking": blocked, "enabled": w.enabled, "main_title": main.title});
            out.push(row.as_object().cloned().unwrap_or_default());
        }
    }
    out
}

pub fn hwnd_of(popup: &Row) -> i64 {
    popup.get("hwnd").and_then(Value::as_i64).unwrap_or(0)
}

/// `press_lone_ok`: the single button of each blocking message box in `listed`, each with
/// its numbered capture (`save` keeps it in the chat and answers its path).
pub fn press_lone_ok_in(
    listed: Vec<Row>,
    describe: impl Fn(&Row) -> (Row, Option<Picture>),
    press: impl Fn(i64) -> Value,
    mut save: impl FnMut(&Picture) -> String,
) -> Vec<Value> {
    let mut done = Vec::new();
    for popup in listed {
        if !popup.get("blocking").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let (info, numbered) = describe(&popup);
        let labels: Vec<String> = info.get("buttons").and_then(Value::as_array).into_iter().flatten().map(|b| b["label"].as_str().unwrap_or_default().to_string()).collect();
        if !is_lone_ok(&popup, &labels) {
            continue;
        }
        let path = numbered.as_ref().map(&mut save).unwrap_or_default();
        let mut result = press(hwnd_of(&popup)).as_object().cloned().unwrap_or_default();
        result.insert("text".into(), info.get("text").cloned().unwrap_or(json!("")));
        result.insert("path".into(), json!(path));
        done.push(Value::Object(result));
    }
    done
}

#[cfg(windows)]
pub use live::*;

#[cfg(windows)]
#[allow(clippy::disallowed_methods)] // every caller runs it inside spawn_blocking
mod live {
    use std::time::{Duration, Instant};

    use serde_json::{json, Value};

    use super::super::images::{self, Button};
    use super::super::win::{self, Hwnd};
    use super::{app_popup_rows, exe_names, is_confirm_button, is_known, is_save_dialog_title, known_rule, rect_row, Row, Top, MAIN_TITLE};
    use crate::sandbox::capture::Picture;

    const UEFN_EXES: [&str; 3] = ["unrealeditorfortnite.exe", "unrealeditorfortnite-win64-shipping.exe", "unrealeditorfortnite-win64-debuggame.exe"];
    const WS_SIZABLE: u32 = 0x0004_0000 | 0x0002_0000 | 0x0001_0000;

    /// One UEFN top-level window (`_enum_uefn_windows`).
    pub struct UefnWindow {
        pub hwnd: Hwnd,
        pub title: String,
        pub cls: String,
        pub owned: bool,
    }

    fn is_uefn_exe(name: &str) -> bool {
        let name = name.to_lowercase();
        UEFN_EXES.contains(&name.as_str()) || name.starts_with("unrealeditorfortnite")
    }

    /// `_enum_uefn_windows`. ponytail: no 60 s pid cache; one process lookup per pid per call.
    pub fn uefn_windows() -> Vec<UefnWindow> {
        let mut seen: Vec<(u32, bool)> = Vec::new();
        let mut out = Vec::new();
        for hwnd in win::top_windows() {
            if !win::visible(hwnd) {
                continue;
            }
            let pid = win::pid(hwnd);
            if pid == 0 {
                continue;
            }
            let uefn = match seen.iter().find(|(p, _)| *p == pid) {
                Some((_, is)) => *is,
                None => {
                    let is = is_uefn_exe(&win::exe_name(pid));
                    seen.push((pid, is));
                    is
                }
            };
            if uefn {
                out.push(UefnWindow { hwnd, title: win::text(hwnd), cls: win::class(hwnd), owned: win::owner(hwnd) != 0 });
            }
        }
        out
    }

    /// `uefn_windows._rect`: `{}` for a hidden or minimized window.
    pub fn rect_of(hwnd: Hwnd) -> Value {
        win::window_box(hwnd).map_or(json!({}), rect_row)
    }

    /// A window with a known popup's title is up, whoever's it is: titles only, so it may be
    /// asked every second.
    pub fn known_on_screen() -> bool {
        win::top_windows().into_iter().any(|hwnd| win::visible(hwnd) && is_known(&win::text(hwnd).trim().to_lowercase()))
    }

    fn fixed_size(hwnd: Hwnd) -> bool {
        let style = win::style(hwnd);
        style != 0 && style & WS_SIZABLE == 0
    }

    /// `list_popups`: UEFN's windows besides the main editor.
    pub fn list_uefn_popups() -> Vec<Row> {
        let windows = uefn_windows();
        let main = windows.iter().find(|w| w.title.trim().to_lowercase() == MAIN_TITLE);
        let blocked = main.is_some_and(|m| !win::enabled(m.hwnd));
        let mut out = Vec::new();
        for w in &windows {
            if w.cls != "UnrealWindow" || w.title.trim().to_lowercase() == MAIN_TITLE {
                continue;
            }
            let rect = rect_of(w.hwnd);
            if rect["width"].as_i64().unwrap_or(0) <= 0 || rect["height"].as_i64().unwrap_or(0) <= 0 {
                continue;
            }
            let row = json!({"hwnd": w.hwnd, "title": w.title, "rect": rect, "blocking": blocked,
                             "dialog": w.owned && fixed_size(w.hwnd), "enabled": win::enabled(w.hwnd)});
            out.push(row.as_object().cloned().unwrap_or_default());
        }
        out
    }

    fn side(rect: &Value, key: &str) -> i32 {
        rect[key].as_i64().unwrap_or(0) as i32
    }

    /// `_grab`: the popup's own pixels first (a window on top hid its buttons from a screen
    /// grab), else the screen inside its rect.
    pub fn grab(rect: &Value, hwnd: Hwnd) -> Option<Picture> {
        if hwnd != 0 {
            if let Some(p) = win::print_window(hwnd, side(rect, "width"), side(rect, "height")) {
                return Some(p);
            }
        }
        win::grab_screen([side(rect, "left"), side(rect, "top"), side(rect, "right"), side(rect, "bottom")])
    }

    fn hwnd_of(popup: &Row) -> Hwnd {
        super::hwnd_of(popup) as Hwnd
    }

    /// `describe_popup`: its buttons, the known rule if any, and the numbered capture.
    pub fn describe_uefn_popup(popup: &Row) -> (Row, Option<Picture>) {
        let picture = grab(&popup["rect"], hwnd_of(popup));
        let buttons = picture.as_ref().map(images::find_buttons).unwrap_or_default();
        let mut out = popup.clone();
        out.insert("buttons".into(), Value::Array(buttons.iter().enumerate().map(|(i, b)| b.row(i + 1)).collect()));
        let title = popup["title"].as_str().unwrap_or_default();
        if let Some((press, label)) = known_rule(title, &buttons) {
            out.insert("known".into(), json!({"press": press, "label": label}));
        }
        (out, picture.map(|p| images::annotate(&p, &buttons)))
    }

    fn find_uefn_popup(hwnd: Hwnd) -> Option<Row> {
        list_uefn_popups().into_iter().find(|p| hwnd_of(p) == hwnd)
    }

    /// `press_button`: a real click on button `n` of a UEFN popup, then the person's window
    /// and pointer back. `marked` is told when a press opened the level past its Verse errors.
    pub fn press_uefn_button(hwnd: Hwnd, n: i64, marked: impl FnOnce()) -> Value {
        let Some(popup) = find_uefn_popup(hwnd) else {
            return json!({"ok": false, "error": format!("no UEFN popup {hwnd} on screen (uefn_popups lists them)")});
        };
        let title = popup["title"].as_str().unwrap_or_default().to_string();
        let buttons = grab(&popup["rect"], hwnd).as_ref().map(images::find_buttons).unwrap_or_default();
        if n < 1 || n as usize > buttons.len() {
            return json!({"ok": false, "error": format!("button {n} not found; this popup shows {}", buttons.len()), "title": title});
        }
        let b = &buttons[n as usize - 1];
        let (person_had, pointer) = (win::foreground(), win::cursor_pos());
        win::pointer(hwnd, "down", b.nx, b.ny, 0);
        win::pointer(hwnd, "up", b.nx, b.ny, 0);
        win::set_cursor_pos(pointer);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut closed = false;
        while Instant::now() < deadline {
            if find_uefn_popup(hwnd).is_none() {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        win::give_foreground_back(person_had, hwnd);
        if closed && matches!(title.trim().to_lowercase().as_str(), "data loss warning" | "verse validation errors") {
            marked();
        }
        let open: Vec<Value> = list_uefn_popups().into_iter().map(|p| p["title"].clone()).collect();
        json!({"ok": true, "title": title, "pressed": n, "closed": closed, "open_popups": open})
    }

    /// The pids of UEFN's windows (`_uefn_pids`), for the Verse-skip file.
    pub fn uefn_pids() -> Vec<u32> {
        let mut pids: Vec<u32> = uefn_windows().iter().map(|w| win::pid(w.hwnd)).filter(|p| *p != 0).collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    // -------------------------------------------------------------- the Save prompt

    fn closed(hwnd: Hwnd) -> bool {
        !win::is_window(hwnd) || !win::visible(hwnd)
    }

    fn give_back(hwnd: Hwnd, person_had: Hwnd) {
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline && !closed(hwnd) {
            std::thread::sleep(Duration::from_millis(50));
        }
        win::give_foreground_back(person_had, hwnd);
    }

    fn enter(hwnd: Hwnd, person_had: Hwnd) -> Value {
        win::post_enter(hwnd);
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if closed(hwnd) {
                return json!({"sent_enter": true, "method": "enter_posted"});
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !win::force_foreground(hwnd, true) {
            win::give_foreground_back(person_had, hwnd);
            return json!({"sent_enter": false, "method": "enter_foreground_denied"});
        }
        win::keystroke_enter();
        give_back(hwnd, person_had);
        json!({"sent_enter": true, "method": "enter_foreground"})
    }

    fn merged(base: &Value, more: Value) -> Value {
        let mut out = base.as_object().cloned().unwrap_or_default();
        out.extend(more.as_object().cloned().unwrap_or_default());
        Value::Object(out)
    }

    /// `_dismiss_win32`: Save/Yes/OK on a UEFN confirm dialog, else Enter on a Save prompt
    /// (or, with `allow_bare_enter`, on UEFN's owned window).
    pub fn dismiss_save_modal(allow_bare_enter: bool) -> Value {
        let windows = uefn_windows();
        let person_had = win::foreground();
        let mut buttons: Vec<(Hwnd, String, Hwnd)> = Vec::new();
        for w in &windows {
            for child in win::children(w.hwnd) {
                if !win::visible(child) || !win::enabled(child) {
                    continue;
                }
                let label = win::text(child);
                if is_confirm_button(&label) {
                    buttons.push((child, label, w.hwnd));
                }
            }
        }
        let base = json!({"ok": true, "uefn_windows": windows.len(), "clicked": false, "sent_enter": false});
        if let Some((button, label, parent)) = buttons.into_iter().next() {
            win::force_foreground(parent, true);
            win::bm_click(button);
            give_back(parent, person_had);
            let title = windows.iter().find(|w| w.hwnd == parent).map(|w| w.title.clone()).unwrap_or_default();
            return merged(&base, json!({"clicked": true, "method": "bm_click", "button": label, "window_title": title}));
        }
        if let Some(target) = windows.iter().find(|w| w.cls == "UnrealWindow" && is_save_dialog_title(&w.title)) {
            return merged(&merged(&base, enter(target.hwnd, person_had)), json!({"window_title": target.title}));
        }
        if allow_bare_enter && !windows.is_empty() {
            let target = windows.iter().find(|w| w.owned).unwrap_or(&windows[0]);
            return merged(&merged(&base, enter(target.hwnd, person_had)), json!({"window_title": target.title}));
        }
        merged(&base, json!({"reason": "no save dialog"}))
    }

    // -------------------------------------------------------------- other apps

    fn app_pids(names: &[String]) -> Vec<(u32, String)> {
        win::processes().into_iter().filter(|(_, _, exe)| names.contains(&exe.to_lowercase())).map(|(pid, _, exe)| (pid, exe)).collect()
    }

    fn top_windows(pids: &[(u32, String)]) -> Vec<Top> {
        let mut out = Vec::new();
        for hwnd in win::top_windows() {
            let pid = win::pid(hwnd);
            let Some((_, exe)) = pids.iter().find(|(p, _)| *p == pid) else { continue };
            if !win::visible(hwnd) {
                continue;
            }
            out.push(Top { hwnd: hwnd as i64, pid, exe: exe.clone(), title: win::text(hwnd), cls: win::class(hwnd), owner: win::owner(hwnd) as i64, enabled: win::enabled(hwnd), rect: rect_row(win::raw_rect(hwnd)) });
        }
        out
    }

    /// `app_popups.list_popups`: each app's windows besides its main one.
    pub fn list_app_popups(app: &str) -> Vec<Row> {
        let pids = app_pids(&exe_names(app));
        if pids.is_empty() {
            return Vec::new();
        }
        app_popup_rows(&top_windows(&pids))
    }

    /// A button of an app popup: a real control (`hwnd`, `label`) or one found in the capture.
    pub struct AppButton {
        pub hwnd: Hwnd,
        pub label: String,
        pub nx: f64,
        pub ny: f64,
        pub primary: bool,
        pub drawn: Option<Button>,
    }

    fn round4(v: f64) -> f64 {
        (v * 10_000.0).round() / 10_000.0
    }

    /// `win32_buttons`: a standard dialog's push buttons, left to right.
    fn win32_buttons(hwnd: Hwnd) -> Vec<AppButton> {
        let [l, t, r, b] = win::raw_rect(hwnd);
        let (bw, bh) = ((r - l) as f64, (b - t) as f64);
        let mut out: Vec<(i32, AppButton)> = Vec::new();
        for child in win::children(hwnd) {
            if win::class(child).to_lowercase() != "button" || !win::visible(child) {
                continue;
            }
            let kind = win::style(child) & 0x0F;
            if kind > 1 || bw == 0.0 || bh == 0.0 {
                continue;
            }
            let [cl, ct, cr, cb] = win::raw_rect(child);
            let (nx, ny) = (round4((f64::from(cl) + f64::from(cr - cl) / 2.0 - f64::from(l)) / bw), round4((f64::from(ct) + f64::from(cb - ct) / 2.0 - f64::from(t)) / bh));
            out.push((cl, AppButton { hwnd: child, label: win::text(child).replace('&', ""), nx, ny, primary: kind == 1, drawn: None }));
        }
        out.sort_by_key(|(x, _)| *x);
        out.into_iter().map(|(_, b)| b).collect()
    }

    fn static_text(hwnd: Hwnd) -> String {
        let parts: Vec<String> = win::children(hwnd)
            .into_iter()
            .filter(|c| matches!(win::class(*c).to_lowercase().as_str(), "static" | "edit") && win::visible(*c))
            .map(|c| win::text(c).trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        parts.join("\n").chars().take(1500).collect()
    }

    fn buttons_of(popup: &Row, picture: Option<&Picture>) -> Vec<AppButton> {
        let real = win32_buttons(hwnd_of(popup));
        if !real.is_empty() {
            return real;
        }
        let drawn = picture.map(images::find_buttons_any).unwrap_or_default();
        drawn.into_iter().map(|b| AppButton { hwnd: 0, label: String::new(), nx: b.nx, ny: b.ny, primary: b.primary, drawn: Some(b) }).collect()
    }

    /// `describe`: the popup's numbered buttons, what it says, and the numbered capture.
    pub fn describe_app_popup(popup: &Row) -> (Row, Option<Picture>) {
        let picture = grab(&popup["rect"], hwnd_of(popup));
        let buttons = buttons_of(popup, picture.as_ref());
        let mut out = popup.clone();
        let rows: Vec<Value> = buttons.iter().enumerate().map(|(i, b)| json!({"n": i + 1, "label": b.label, "nx": b.nx, "ny": b.ny, "primary": b.primary})).collect();
        out.insert("buttons".into(), Value::Array(rows));
        let said = static_text(hwnd_of(popup));
        if !said.is_empty() {
            out.insert("text".into(), json!(said));
        }
        let numbered = picture.map(|p| {
            let (w, h) = (f64::from(p.width), f64::from(p.height));
            let boxes: Vec<Button> = buttons
                .iter()
                .map(|b| {
                    b.drawn.clone().unwrap_or(Button {
                        x0: (b.nx * w) as i64 - 30,
                        x1: (b.nx * w) as i64 + 30,
                        y0: (b.ny * h) as i64 - 10,
                        y1: (b.ny * h) as i64 + 10,
                        nx: b.nx,
                        ny: b.ny,
                        primary: b.primary,
                    })
                })
                .collect();
            images::annotate(&p, &boxes)
        });
        (out, numbered)
    }

    fn find_app_popup(hwnd: Hwnd) -> Option<Row> {
        list_app_popups("").into_iter().find(|p| hwnd_of(p) == hwnd)
    }

    fn wait_closed(hwnd: Hwnd, seconds: f64) -> bool {
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        while Instant::now() < deadline {
            if find_app_popup(hwnd).is_none() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        find_app_popup(hwnd).is_none()
    }

    /// `app_popups.press`: BM_CLICK on a real button; a drawn one gets a real click (and
    /// Enter for the default), the person's window and pointer back after.
    /// ponytail: a popup is looked up among every known app's, as Python's `_find` does.
    pub fn press_app_button(hwnd: Hwnd, n: i64) -> Value {
        let Some(popup) = find_app_popup(hwnd) else {
            return json!({"ok": false, "error": format!("no app popup {hwnd} on screen (ducky_app_popups lists them)")});
        };
        let picture = grab(&popup["rect"], hwnd);
        let buttons = buttons_of(&popup, picture.as_ref());
        if n < 1 || n as usize > buttons.len() {
            return json!({"ok": false, "error": format!("button {n} not found; this popup shows {}", buttons.len()), "title": popup["title"]});
        }
        let b = &buttons[n as usize - 1];
        if b.hwnd != 0 {
            win::bm_click(b.hwnd);
        } else {
            let (person_had, pointer) = (win::foreground(), win::cursor_pos());
            win::force_foreground(hwnd, false);
            std::thread::sleep(Duration::from_millis(150));
            win::pointer(hwnd, "down", b.nx, b.ny, 0);
            win::pointer(hwnd, "up", b.nx, b.ny, 0);
            if !wait_closed(hwnd, 1.5) && b.primary {
                win::key(hwnd, "Enter", true);
                win::key(hwnd, "Enter", false);
                wait_closed(hwnd, 1.5);
            }
            win::set_cursor_pos(pointer);
            win::give_foreground_back(person_had, hwnd);
        }
        let closed = wait_closed(hwnd, 2.0);
        let app = popup["app"].as_str().unwrap_or_default().to_string();
        let open: Vec<Value> = list_app_popups(&app).into_iter().map(|p| p["title"].clone()).collect();
        json!({"ok": true, "title": popup["title"], "app": app, "pressed": n, "label": b.label, "closed": closed, "open_popups": open})
    }

    /// `press_lone_ok`: the single button of each blocking message box of `app`, each with
    /// its numbered capture (`save` keeps it in the chat and answers its path).
    pub fn press_lone_ok(app: &str, save: impl FnMut(&Picture) -> String) -> Vec<Value> {
        super::press_lone_ok_in(list_app_popups(app), describe_app_popup, |hwnd| press_app_button(hwnd as Hwnd, 1), save)
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(primary: bool) -> Button {
        Button { x0: 0, y0: 0, x1: 40, y1: 20, nx: 0.5, ny: 0.9, primary }
    }

    #[test]
    fn known_popups_need_their_layout() {
        let four = |at: usize| (1..=4).map(|i| button(i == at)).collect::<Vec<_>>();
        assert_eq!(known_rule(" Verse Build Errors ", &four(4)), Some((3, "Skip Rebuild")));
        assert_eq!(known_rule("Verse Build Errors", &four(2)), None);
        assert_eq!(known_rule("Data Loss Warning", &[button(false), button(false)]), Some((1, "Skip Rebuild & Continue")));
        assert_eq!(known_rule("Data Loss Warning", &[button(true), button(false)]), None);
        assert_eq!(known_rule("Other", &four(4)), None);
    }

    #[test]
    fn save_prompts_and_confirm_buttons() {
        assert!(is_save_dialog_title("Save Content"));
        assert!(!is_save_dialog_title("Save Level As"));
        assert!(!is_save_dialog_title("Delete Assets"));
        assert!(is_confirm_button("&Save"));
        assert!(is_confirm_button(" Yes "));
        assert!(!is_confirm_button("Don't Save"));
        assert!(!is_confirm_button("Save As..."));
    }

    #[test]
    fn lone_buttons_are_only_safe_message_boxes() {
        let popup = |title: &str, blocking: bool, w: i64| json!({"title": title, "blocking": blocking, "enabled": true, "rect": {"width": w, "height": 200}}).as_object().cloned().unwrap();
        assert!(is_lone_button_popup(&popup("Unable to Refresh", true, 400), &[true]));
        assert!(!is_lone_button_popup(&popup("Unable to Refresh", false, 400), &[true]));
        assert!(!is_lone_button_popup(&popup("Delete Assets", true, 400), &[true]));
        assert!(!is_lone_button_popup(&popup("Conflicting Changes", true, 400), &[true]));
        assert!(!is_lone_button_popup(&popup("Unable to Refresh", true, 2000), &[true]));
        assert!(!is_lone_button_popup(&popup("Unable to Refresh", true, 400), &[true, false]));
        assert!(is_lone_ok(&popup("Import Failed", true, 400), &["OK".into()]));
        assert!(!is_lone_ok(&popup("Save project", true, 400), &["OK".into()]));
        assert!(!is_lone_ok(&popup("Notice", true, 400), &["Buy now".into()]));
        assert!(!is_lone_ok(&popup("", true, 400), &["OK".into()]));
    }

    #[test]
    fn app_names_resolve_aliases_and_exes() {
        assert_eq!(exe_names("AE"), vec!["afterfx.exe"]);
        assert_eq!(exe_names("ai"), vec!["illustrator.exe"]);
        assert_eq!(exe_names("Foo.exe"), vec!["foo.exe"]);
        assert!(exe_names("").len() > 10);
        assert!(exe_names("krita").is_empty());
    }
}
