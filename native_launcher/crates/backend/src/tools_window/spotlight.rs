//! Show me on a window (`window_spotlight.prepare_window_show`): find the window each step
//! names, pin each box to its nearest corner, and save the first box drawn on a capture for
//! the agent. The launcher draws the overlay (its `spotlight` event, [`begin`]) and answers
//! through `__spotlight_closed`.

use regex::RegexBuilder;
use serde_json::{json, Map, Value};

use super::{Hwnd, Win};
use crate::sandbox::capture::{png, Picture};
use crate::store::pyjson::repr;

const MIN_PX: f64 = 8.0;
const RING: [u8; 3] = [124, 92, 255];
pub const WAYLAND_NOTE: &str = "Wayland does not let an app draw over other apps' windows, so the desktop spotlight is off here. Ducky can only highlight controls inside its own window.";
/// The answer on a Mac or Linux: no launcher there draws on other programs yet.
pub const WINDOWS_ONLY: &str = "The desktop spotlight only works on Windows so far.";
/// How long a spotlight stays up when nobody closes it: as long as `ducky_ui_show` waits.
pub const TIME_LIMIT_MS: u64 = 900_000;

/// The launcher's `spotlight` event for request `request_id` (`params` as
/// [`prepare_window_show`] built them, with `wait`), or the answer when nothing can draw
/// it. `windows`: this is Windows; `attached`: a launcher reads this backend's events.
pub fn launch(request_id: &str, params: &Map<String, Value>, windows: bool, attached: bool) -> Result<Value, Value> {
    if !windows {
        return Err(json!({"ok": false, "error": WINDOWS_ONLY}));
    }
    if !params.get("steps").and_then(Value::as_array).is_some_and(|steps| !steps.is_empty()) {
        return Err(json!({"ok": false, "error": "nothing to show"}));
    }
    if !attached {
        return Err(json!({"ok": false, "error": "panel not open"}));
    }
    let mut data = params.clone();
    data.insert("id".into(), request_id.into());
    data.entry("ttl_ms").or_insert(TIME_LIMIT_MS.into());
    Ok(Value::Object(data))
}

/// Put the spotlight for `request_id` up: None once the launcher has it (it answers that id
/// through `__spotlight_closed`), else the answer at once.
pub fn begin(request_id: &str, params: &Map<String, Value>) -> Option<Value> {
    match launch(request_id, params, cfg!(windows), launcher::attached()) {
        Ok(data) => {
            launcher::send(data);
            None
        }
        Err(answer) => Some(answer),
    }
}

#[cfg(not(test))]
mod launcher {
    pub fn attached() -> bool {
        crate::launcher_attached()
    }
    pub fn send(data: serde_json::Value) {
        crate::launcher_event("spotlight", data);
    }
}

/// A test's launcher: every spotlight event lands in [`launcher::SENT`] (this thread's).
#[cfg(test)]
pub mod launcher {
    use std::cell::RefCell;

    thread_local! {
        pub static SENT: RefCell<Vec<serde_json::Value>> = const { RefCell::new(Vec::new()) };
    }

    pub fn attached() -> bool {
        true
    }
    pub fn send(data: serde_json::Value) {
        SENT.with(|sent| sent.borrow_mut().push(data));
    }
}

/// What the spotlight reads from the desktop. [`prepare_window_show`] uses the real one.
pub trait Desk {
    fn wayland(&self) -> bool;
    /// `list_uefn_windows`: UEFN's windows, rect `{}` when hidden.
    fn uefn_windows(&self) -> Vec<Win>;
    /// `_list_top_windows`: every shown, titled top-level window.
    fn top_windows(&self) -> Vec<Win>;
    /// `_window_info`: one shown window by its handle.
    fn window(&self, hwnd: Hwnd) -> Option<Win>;
    fn grab(&self, bounds: [i32; 4]) -> Option<Picture>;
    /// `save_capture_for_agents(png, prefix="spotlight")`.
    fn save(&self, png: &[u8]) -> Result<Value, String>;
    /// Above every other window: the box is drawn on what is on screen there, so a window behind
    /// another one had the other one highlighted.
    fn front(&self, _hwnd: Hwnd) {}
    /// The window's program (`blender.exe`), "" when unknown.
    fn program(&self, _hwnd: Hwnd) -> String {
        String::new()
    }
    /// One of Ducky's own windows, which a title pattern never means.
    fn ours(&self, _hwnd: Hwnd) -> bool {
        false
    }
}

fn row(w: &Win) -> Value {
    json!({"ok": true, "hwnd": w.hwnd, "title": w.title, "rect": w.rect, "owned": w.owned})
}

fn side(rect: &Value, key: &str) -> i64 {
    rect[key].as_i64().unwrap_or(0)
}

/// `_largest`: the biggest unowned window (the first on a tie), else the biggest of all.
fn largest(wins: &[Win]) -> Value {
    let unowned: Vec<&Win> = wins.iter().filter(|w| !w.owned).collect();
    let pool: Vec<&Win> = if unowned.is_empty() { wins.iter().collect() } else { unowned };
    let area = |w: &Win| side(&w.rect, "width") * side(&w.rect, "height");
    let mut best = pool[0];
    for w in &pool[1..] {
        if area(w) > area(best) {
            best = w;
        }
    }
    row(best)
}

/// `resolve_window`: `uefn`, a window title regex, or a handle.
pub fn resolve_window(desk: &dyn Desk, spec: &str) -> Value {
    let name = Some(spec.trim()).filter(|s| !s.is_empty()).unwrap_or("uefn");
    if name.bytes().all(|b| b.is_ascii_digit()) {
        let hwnd = name.parse::<Hwnd>().unwrap_or(0);
        return desk.window(hwnd).map(|w| row(&Win { owned: false, ..w })).unwrap_or_else(|| json!({"ok": false, "error": format!("window {hwnd} is not visible")}));
    }
    if name.eq_ignore_ascii_case("uefn") {
        let wins: Vec<Win> = desk.uefn_windows().into_iter().filter(|w| w.rect.as_object().is_some_and(|r| !r.is_empty())).collect();
        return if wins.is_empty() { json!({"ok": false, "error": "UEFN is not open"}) } else { largest(&wins) };
    }
    let pat = match RegexBuilder::new(name).case_insensitive(true).build() {
        Ok(p) => p,
        Err(e) => return json!({"ok": false, "error": format!("bad window pattern: {e}")}),
    };
    let hits: Vec<Win> = desk.top_windows().into_iter().filter(|w| pat.is_match(&w.title) && !desk.ours(w.hwnd)).collect();
    if hits.is_empty() {
        return json!({"ok": false, "error": format!("no window matching {}", repr(&json!(name)))});
    }
    // "Blender" is Blender, not the browser with a page about it.
    let (own, others): (Vec<Win>, Vec<Win>) = hits.into_iter().partition(|w| is_program(&desk.program(w.hwnd), name));
    largest(if own.is_empty() { &others } else { &own })
}

/// `blender.exe` is the program "Blender" names.
fn is_program(exe: &str, name: &str) -> bool {
    let plain = |s: &str| s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let (exe, name) = (plain(exe.to_lowercase().trim_end_matches(".exe")), plain(name));
    exe.len() > 1 && name.len() > 1 && (exe.contains(&name) || name.contains(&exe))
}

fn frac(box_: &Value, key: &str) -> f64 {
    match &box_[key] {
        Value::String(s) => s.trim().parse().unwrap_or(0.0),
        v => v.as_f64().unwrap_or(0.0),
    }
}

/// `anchor_box`: a fraction box pinned to the window corner nearest it, in pixels.
pub fn anchor_box(box_: &Value, win_w: i64, win_h: i64) -> Value {
    let (width, height) = (win_w.max(1) as f64, win_h.max(1) as f64);
    let (mut x, mut y) = (frac(box_, "x") * width, frac(box_, "y") * height);
    let (w, h) = (MIN_PX.max(frac(box_, "w") * width), MIN_PX.max(frac(box_, "h") * height));
    if x + w > width {
        x = (width - w).max(0.0);
    }
    if y + h > height {
        y = (height - h).max(0.0);
    }
    let (ax, ox) = if x + w / 2.0 <= width / 2.0 { ("left", x) } else { ("right", width - (x + w)) };
    let (ay, oy) = if y + h / 2.0 <= height / 2.0 { ("top", y) } else { ("bottom", height - (y + h)) };
    json!({"ax": ax, "ay": ay, "ox": ox, "oy": oy, "w": w, "h": h})
}

/// `str(step.get(key) or "")`.
fn text_of(step: &Value, key: &str) -> String {
    step.get(key).filter(|v| crate::store::pyjson::truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_default()
}

fn spec_of(step: &Value, default_window: &str) -> String {
    let given = step.get("window").filter(|v| crate::store::pyjson::truthy(v)).map(crate::store::pyjson::pystr);
    let spec = given.unwrap_or_else(|| Some(default_window).filter(|d| !d.is_empty()).unwrap_or("uefn").to_string());
    Some(spec.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "uefn".into())
}

/// `_annotate`: the window captured with the box outlined (4 px, inside the box), saved.
pub fn annotate(desk: &dyn Desk, hwnd: Hwnd, box_: &Value) -> Value {
    let Some(found) = desk.window(hwnd) else { return json!({"capture_error": "window is not visible"}) };
    let bounds = ["left", "top", "right", "bottom"].map(|k| side(&found.rect, k) as i32);
    let Some(mut p) = desk.grab(bounds) else { return json!({"capture_error": "the screen could not be read"}) };
    let (width, height) = (f64::from(p.width), f64::from(p.height));
    let x = (frac(box_, "x") * width) as i64;
    let y = (frac(box_, "y") * height) as i64;
    let w = 2.max((frac(box_, "w") * width) as i64);
    let h = 2.max((frac(box_, "h") * height) as i64);
    for py in y..=y + h {
        for px in x..=x + w {
            let edge = px < x + 4 || px > x + w - 4 || py < y + 4 || py > y + h - 4;
            if edge && px >= 0 && py >= 0 && px < i64::from(p.width) && py < i64::from(p.height) {
                let at = (py as usize * p.width as usize + px as usize) * 3;
                p.rgb[at..at + 3].copy_from_slice(&RING);
            }
        }
    }
    match desk.save(&png(&p)) {
        Ok(saved) if saved["ok"] == json!(true) => {
            let path = saved["path"].as_str().unwrap_or_default().to_string();
            let capture = saved["capture_path"].as_str().filter(|s| !s.is_empty()).map_or(path.clone(), str::to_string);
            json!({"path": path, "capture_path": capture, "media_url": saved["media_url"].as_str().unwrap_or_default()})
        }
        Ok(saved) => json!({"capture_error": saved["error"].as_str().unwrap_or("screenshot was not saved")}),
        Err(e) => json!({"capture_error": e}),
    }
}

/// `prepare_window_show` on any desk: `{"rpc": {hwnd, window, steps}, "preview": {...}}`, or
/// `{"error": ...}` (with `"reason": "wayland"` there).
pub fn prepare(desk: &dyn Desk, steps: &[Value], default_window: &str) -> Value {
    if steps.is_empty() {
        return json!({"error": "nothing to show"});
    }
    if desk.wayland() {
        return json!({"error": WAYLAND_NOTE, "reason": "wayland"});
    }
    let mut cache: Vec<(String, Value)> = Vec::new();
    let mut prepared = Vec::new();
    for step in steps {
        let spec = spec_of(step, default_window);
        let found = match cache.iter().find(|(s, _)| *s == spec) {
            Some((_, f)) => f.clone(),
            None => {
                let f = resolve_window(desk, &spec);
                cache.push((spec, f.clone()));
                f
            }
        };
        if found["ok"] != json!(true) {
            return json!({"error": found["error"].as_str().unwrap_or("window not found")});
        }
        let anchor = anchor_box(&step["box"], side(&found["rect"], "width"), side(&found["rect"], "height"));
        prepared.push(json!({
            "title": text_of(step, "title"),
            "body": text_of(step, "body"),
            "click": step.get("click").is_some_and(crate::store::pyjson::truthy),
            "hwnd": found["hwnd"],
            "anchor": anchor,
        }));
    }
    let first_spec = spec_of(&steps[0], default_window);
    let first = &cache.iter().find(|(s, _)| *s == first_spec).expect("the first step was resolved").1;
    let hwnd = first["hwnd"].as_i64().unwrap_or(0);
    desk.front(hwnd);
    let preview = annotate(desk, hwnd, &steps[0]["box"]);
    let title = first["title"].as_str().unwrap_or_default();
    let label = [title, default_window].into_iter().find(|s| !s.is_empty()).unwrap_or("uefn");
    json!({"rpc": {"hwnd": hwnd, "window": label, "steps": prepared}, "preview": preview})
}

/// The desktop as it is. ponytail: on Linux a window by id comes from wmctrl's client list,
/// where Python asks Xlib about any window; on Linux the title list is wmctrl's too.
struct Live {
    conv_id: String,
}

impl Desk for Live {
    fn wayland(&self) -> bool {
        cfg!(target_os = "linux") && super::x11::is_wayland(&super::host::System)
    }
    fn uefn_windows(&self) -> Vec<Win> {
        super::sys::windows()
    }
    fn top_windows(&self) -> Vec<Win> {
        os::top_windows()
    }
    fn window(&self, hwnd: Hwnd) -> Option<Win> {
        os::window(hwnd)
    }
    fn grab(&self, bounds: [i32; 4]) -> Option<Picture> {
        super::sys::grab_screen(bounds)
    }
    fn save(&self, png: &[u8]) -> Result<Value, String> {
        super::live::save_capture(png, "spotlight", &self.conv_id)
    }
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods)] // `prepare_window_show` runs inside spawn_blocking
    fn front(&self, hwnd: Hwnd) {
        if super::win::raise_now(hwnd as super::win::Hwnd) {
            // It draws itself before the capture reads the screen.
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
    #[cfg(windows)]
    fn program(&self, hwnd: Hwnd) -> String {
        super::win::exe_name(super::win::pid(hwnd as super::win::Hwnd))
    }
    #[cfg(windows)]
    fn ours(&self, hwnd: Hwnd) -> bool {
        super::win::is_ours(hwnd as super::win::Hwnd)
    }
}

#[cfg(windows)]
mod os {
    use super::super::popups::rect_row;
    use super::super::win;
    use super::{Hwnd, Win};

    pub fn window(hwnd: Hwnd) -> Option<Win> {
        let b = win::window_box(hwnd as win::Hwnd)?;
        Some(Win { hwnd, title: win::text(hwnd as win::Hwnd), owned: false, rect: rect_row(b) })
    }
    pub fn top_windows() -> Vec<Win> {
        win::top_windows()
            .into_iter()
            .filter(|h| win::visible(*h))
            .filter_map(|h| {
                let b = win::window_box(h)?;
                let title = win::text(h);
                (!title.is_empty()).then(|| Win { hwnd: h as Hwnd, title, owned: win::owner(h) != 0, rect: rect_row(b) })
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
mod os {
    use super::super::host::System;
    use super::super::popups::rect_row;
    use super::super::x11;
    use super::{Hwnd, Win};

    pub fn window(hwnd: Hwnd) -> Option<Win> {
        top_windows().into_iter().find(|w| w.hwnd == hwnd)
    }
    pub fn top_windows() -> Vec<Win> {
        x11::x11_windows(&System).into_iter().filter(|w| !w.title.is_empty()).map(|w| Win { hwnd: w.xid, owned: w.transient_for != 0, rect: rect_row(w.rect), title: w.title }).collect()
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::{Hwnd, Win};

    pub fn window(_hwnd: Hwnd) -> Option<Win> {
        None
    }
    pub fn top_windows() -> Vec<Win> {
        Vec::new()
    }
}

/// `prepare_window_show(steps, default_window)` for `ducky_ui_show`'s box steps. It reads
/// the desktop and writes the capture: call it inside `spawn_blocking`. `conv_id` is the
/// calling chat (the capture lands in its attachments; empty: Ducky's tool captures).
pub fn prepare_window_show(steps: &[Value], default_window: &str, conv_id: &str) -> Value {
    prepare(&Live { conv_id: conv_id.to_string() }, steps, default_window)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::sandbox::capture::read_own_png;

    /// The same desk and answers as `tests/parity/test_windowtools_spotlight.py`.
    #[derive(Default)]
    struct Fake {
        uefn: bool,
        saved: RefCell<Vec<Vec<u8>>>,
    }

    fn win(hwnd: Hwnd, title: &str, owned: bool, w: i32, h: i32) -> Win {
        Win { hwnd, title: title.into(), owned, rect: super::super::popups::rect_row([0, 0, w, h]) }
    }

    impl Desk for Fake {
        fn wayland(&self) -> bool {
            false
        }
        fn uefn_windows(&self) -> Vec<Win> {
            if self.uefn { vec![win(21, "Unreal Editor for Fortnite", false, 200, 100), win(22, "", false, 0, 0)] } else { Vec::new() }
        }
        fn top_windows(&self) -> Vec<Win> {
            vec![win(11, "Notepad - a.txt", false, 200, 100), win(12, "Notepad small", false, 50, 50), win(13, "Notepad dialog", true, 1000, 1000)]
        }
        fn window(&self, hwnd: Hwnd) -> Option<Win> {
            self.top_windows().into_iter().find(|w| w.hwnd == hwnd)
        }
        fn grab(&self, [l, t, r, b]: [i32; 4]) -> Option<Picture> {
            let (width, height) = ((r - l) as u32, (b - t) as u32);
            Some(Picture { width, height, rgb: vec![10; (width * height * 3) as usize] })
        }
        fn save(&self, png: &[u8]) -> Result<Value, String> {
            self.saved.borrow_mut().push(png.to_vec());
            Ok(json!({"ok": true, "path": "/x/spotlight.png", "media_url": "u"}))
        }
    }

    fn steps() -> Vec<Value> {
        vec![
            json!({"window": "notepad", "box": {"x": 0.125, "y": 0.25, "w": 0.25, "h": 0.125}, "title": "Save", "body": "Saves.", "click": true}),
            json!({"window": "notepad", "box": {"x": 0.75, "y": 0.75, "w": 0.125, "h": 0.125}}),
        ]
    }

    #[test]
    fn steps_pin_to_the_largest_unowned_match_and_the_first_box_is_drawn() {
        let desk = Fake::default();
        let out = prepare(&desk, &steps(), "uefn");
        assert_eq!(
            out,
            json!({"rpc": {"hwnd": 11, "window": "Notepad - a.txt", "steps": [
                {"title": "Save", "body": "Saves.", "click": true, "hwnd": 11, "anchor": {"ax": "left", "ay": "top", "ox": 25.0, "oy": 25.0, "w": 50.0, "h": 12.5}},
                {"title": "", "body": "", "click": false, "hwnd": 11, "anchor": {"ax": "right", "ay": "bottom", "ox": 25.0, "oy": 12.5, "w": 25.0, "h": 12.5}},
            ]}, "preview": {"path": "/x/spotlight.png", "capture_path": "/x/spotlight.png", "media_url": "u"}})
        );
        let p = read_own_png(&desk.saved.borrow()[0]).unwrap();
        let at = |x: usize, y: usize| p.rgb[(y * 200 + x) * 3..(y * 200 + x) * 3 + 3].to_vec();
        for (x, y) in [(25, 25), (28, 30), (75, 37), (50, 34), (72, 26)] {
            assert_eq!(at(x, y), RING.to_vec(), "({x}, {y})");
        }
        for (x, y) in [(24, 25), (50, 30), (76, 37), (50, 38), (29, 29)] {
            assert_eq!(at(x, y), vec![10, 10, 10], "({x}, {y})");
        }
    }

    /// A bigger browser window with the program's name in its page, and Ducky's own chat about it.
    #[derive(Default)]
    struct Busy {
        fronted: RefCell<Vec<Hwnd>>,
    }

    impl Desk for Busy {
        fn wayland(&self) -> bool {
            false
        }
        fn uefn_windows(&self) -> Vec<Win> {
            Vec::new()
        }
        fn top_windows(&self) -> Vec<Win> {
            vec![win(1, "Blender tips - UEFN Ducky", false, 900, 900), win(2, "Blender manual - Google Chrome", false, 800, 800), win(3, "car.blend - Blender 5.1", false, 300, 200)]
        }
        fn window(&self, hwnd: Hwnd) -> Option<Win> {
            self.top_windows().into_iter().find(|w| w.hwnd == hwnd)
        }
        fn grab(&self, _: [i32; 4]) -> Option<Picture> {
            assert_eq!(*self.fronted.borrow(), [3], "in front before the picture is taken");
            None
        }
        fn save(&self, _: &[u8]) -> Result<Value, String> {
            Err(String::new())
        }
        fn front(&self, hwnd: Hwnd) {
            self.fronted.borrow_mut().push(hwnd);
        }
        fn program(&self, hwnd: Hwnd) -> String {
            ["", "UEFN-Ducky.exe", "chrome.exe", "blender.exe"][hwnd as usize].into()
        }
        fn ours(&self, hwnd: Hwnd) -> bool {
            hwnd == 1
        }
    }

    #[test]
    fn a_program_is_its_own_window_in_front_not_a_page_about_it() {
        let desk = Busy::default();
        let out = prepare(&desk, &[json!({"window": "Blender", "box": {"x": 0, "y": 0, "w": 0.5, "h": 0.5}, "title": "File"})], "uefn");
        assert_eq!((&out["rpc"]["hwnd"], desk.fronted.borrow().len()), (&json!(3), 1));
        // A page is found by its own words, Ducky's window by none.
        assert_eq!(resolve_window(&desk, "manual")["hwnd"], 2);
        assert_eq!(resolve_window(&desk, "tips")["ok"], false);
    }

    #[test]
    fn the_launcher_gets_the_steps_with_an_id_and_a_time_limit() {
        let params = json!({"hwnd": 11, "window": "Notepad", "steps": [{"hwnd": 11}], "wait": true}).as_object().cloned().unwrap();
        let data = launch("r1", &params, true, true).unwrap();
        assert_eq!(data, json!({"hwnd": 11, "window": "Notepad", "steps": [{"hwnd": 11}], "wait": true, "id": "r1", "ttl_ms": TIME_LIMIT_MS}));
        // A Mac or Linux answers in plain words at once: nothing waits for a drawing.
        assert_eq!(launch("r1", &params, false, true), Err(json!({"ok": false, "error": WINDOWS_ONLY})));
        assert_eq!(launch("r1", &params, true, false), Err(json!({"ok": false, "error": "panel not open"})));
        let empty = json!({"steps": []}).as_object().cloned().unwrap();
        assert_eq!(launch("r1", &empty, true, true), Err(json!({"ok": false, "error": "nothing to show"})));
    }

    #[test]
    fn refusals() {
        let desk = Fake::default();
        assert_eq!(prepare(&desk, &[], "uefn"), json!({"error": "nothing to show"}));
        assert_eq!(prepare(&desk, &[json!({"box": {"x": 0, "y": 0, "w": 0.5, "h": 0.5}})], ""), json!({"error": "UEFN is not open"}));
        assert_eq!(prepare(&desk, &[json!({"window": "nomatch", "box": {}})], "uefn"), json!({"error": "no window matching 'nomatch'"}));
        assert_eq!(prepare(&desk, &[json!({"window": "99", "box": {}})], "uefn"), json!({"error": "window 99 is not visible"}));
        let uefn = Fake { uefn: true, ..Fake::default() };
        let out = prepare(&uefn, &[json!({"box": {"x": 0.5, "y": 0.5, "w": 0.25, "h": 0.25}})], "uefn");
        assert_eq!(out["rpc"]["hwnd"], 21);
        assert_eq!(out["rpc"]["window"], "Unreal Editor for Fortnite");
        assert_eq!(out["preview"], json!({"capture_error": "window is not visible"}));
    }
}
