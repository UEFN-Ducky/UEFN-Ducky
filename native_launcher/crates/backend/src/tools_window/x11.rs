//! The window tools on Linux (X11), as Python's `frontend/native_capture.x11_windows`,
//! `uefn_modal._dismiss_x11`, `uefn_popups._x11_popups`, `app_popups` and
//! `win_clipboard` do them: windows from `wmctrl -lpG` + `xprop`, input through `xdotool`,
//! pixels from `grim` (Wayland) or ImageMagick's `import` (X11), the clipboard from
//! `wl-paste` / `xclip`. Every call goes through a [`Host`], so the tests run it anywhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use serde_json::{json, Value};

use super::host::Host;
use super::images::{self, Button};
use super::popups::{self, app_popup_rows, exe_names, hwnd_of, known_rule, rect_row, Row, Top, MAIN_TITLE};
use crate::sandbox::capture::Picture;

pub const WAYLAND_REASON: &str = "Wayland does not let one app see or click another app's windows, so app popups can't be listed or pressed here. Log in to an X11 (Xorg) session to use them.";
pub const XDOTOOL_MISSING: &str = "xdotool is not installed; app popups click through it (apt install xdotool)";
const UEFN_EXES: [&str; 2] = ["unrealeditorfortnite-win64-shipping.exe", "unrealeditorfortnite.exe"];

/// One mapped top-level window (`x11_windows`).
#[derive(Clone, Debug, PartialEq)]
pub struct XWindow {
    pub xid: i64,
    pub pid: u32,
    pub title: String,
    pub cls: String,
    pub transient_for: i64,
    pub modal: bool,
    /// `[left, top, right, bottom]`.
    pub rect: [i32; 4],
}

impl XWindow {
    fn sized(&self) -> bool {
        self.rect[2] > self.rect[0] && self.rect[3] > self.rect[1]
    }
}

pub fn is_wayland(h: &dyn Host) -> bool {
    h.env("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) || h.env("XDG_SESSION_TYPE").is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"))
}

fn stdout_of(h: &dyn Host, argv: &[&str]) -> Option<String> {
    h.run(argv).filter(|o| o.code == 0).map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// `_xdotool`: its stdout whatever it exits with; an error only when it is not installed.
fn xdotool(h: &dyn Host, args: &[&str]) -> Result<String, String> {
    if !h.has("xdotool") {
        return Err(XDOTOOL_MISSING.to_string());
    }
    let mut argv = vec!["xdotool"];
    argv.extend_from_slice(args);
    Ok(h.run(&argv).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default())
}

fn parse_xid(s: &str) -> Option<i64> {
    let s = s.trim();
    match s.strip_prefix("0x") {
        Some(hex) => i64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

/// The first `n` whitespace-separated fields of `line`, and what is left after them.
fn fields(line: &str, n: usize) -> Option<(Vec<&str>, &str)> {
    let mut rest = line;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        out.push(&rest[..end]);
        rest = &rest[end..];
    }
    Some((out, rest.trim()))
}

/// What `xprop -id X WM_TRANSIENT_FOR _NET_WM_STATE WM_CLASS` says: (transient_for, modal,
/// hidden, class).
pub fn parse_xprop(text: &str) -> (i64, bool, bool, String) {
    let (mut transient, mut modal, mut hidden, mut cls) = (0, false, false, String::new());
    for line in text.lines() {
        if line.starts_with("WM_TRANSIENT_FOR") {
            transient = line.rsplit_once('#').and_then(|(_, id)| parse_xid(id)).unwrap_or(0);
        } else if line.starts_with("_NET_WM_STATE") {
            modal = line.contains("_NET_WM_STATE_MODAL");
            hidden = line.contains("_NET_WM_STATE_HIDDEN");
        } else if line.starts_with("WM_CLASS") {
            cls = line.split('"').nth(3).unwrap_or_default().to_string();
        }
    }
    (transient, modal, hidden, cls)
}

/// `x11_windows`: the window manager's client list, minimized windows left out.
pub fn x11_windows(h: &dyn Host) -> Vec<XWindow> {
    let Some(list) = stdout_of(h, &["wmctrl", "-lpG"]) else { return Vec::new() };
    let mut out = Vec::new();
    for line in list.lines() {
        let Some((f, title)) = fields(line, 8) else { continue };
        let (Some(xid), Ok(pid)) = (parse_xid(f[0]), f[2].parse::<u32>()) else { continue };
        let num = |i: usize| f[i].parse::<i32>().unwrap_or(0);
        let (x, y, w, hh) = (num(3), num(4), num(5), num(6));
        let props = stdout_of(h, &["xprop", "-id", f[0], "WM_TRANSIENT_FOR", "_NET_WM_STATE", "WM_CLASS"]).unwrap_or_default();
        let (transient_for, modal, hidden, cls) = parse_xprop(&props);
        if hidden {
            continue;
        }
        out.push(XWindow { xid, pid, title: title.chars().take(200).collect(), cls, transient_for, modal, rect: [x, y, x + w, y + hh] });
    }
    out
}

fn base_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or_default().to_lowercase()
}

/// `proton.uefn_pids`: the UEFN processes Wine/Proton runs.
pub fn uefn_pids(h: &dyn Host) -> Vec<u32> {
    let mut pids: Vec<u32> = h.procs().into_iter().filter(|p| UEFN_EXES.contains(&base_name(&p.argv0).as_str())).map(|p| p.pid).collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// `_x11_uefn_windows`.
pub fn uefn_windows(h: &dyn Host) -> Vec<XWindow> {
    let pids = uefn_pids(h);
    if pids.is_empty() {
        return Vec::new();
    }
    x11_windows(h).into_iter().filter(|w| pids.contains(&w.pid)).collect()
}

// ------------------------------------------------------------------ pixels

/// A binary PPM (`P6`, 8 bits) as a picture.
pub fn parse_ppm(b: &[u8]) -> Option<Picture> {
    let mut at = 0;
    let mut head: Vec<&str> = Vec::new();
    while head.len() < 4 {
        while at < b.len() && (b[at].is_ascii_whitespace() || b[at] == b'#') {
            if b[at] == b'#' {
                while at < b.len() && b[at] != b'\n' {
                    at += 1;
                }
            } else {
                at += 1;
            }
        }
        let start = at;
        while at < b.len() && !b[at].is_ascii_whitespace() {
            at += 1;
        }
        if start == at {
            return None;
        }
        head.push(std::str::from_utf8(&b[start..at]).ok()?);
    }
    if head[0] != "P6" || head[3] != "255" {
        return None;
    }
    let (width, height): (u32, u32) = (head[1].parse().ok()?, head[2].parse().ok()?);
    let size = (width as usize).checked_mul(height as usize)?.checked_mul(3)?;
    let rgb = b.get(at + 1..at + 1 + size)?.to_vec();
    Some(Picture { width, height, rgb })
}

fn side(rect: &Value, key: &str) -> i32 {
    rect[key].as_i64().unwrap_or(0) as i32
}

/// `grab_image(left, top, width, height)`.
pub fn grab(h: &dyn Host, rect: &Value) -> Option<Picture> {
    let (l, t, w, hh) = (side(rect, "left"), side(rect, "top"), side(rect, "width"), side(rect, "height"));
    if w <= 0 || hh <= 0 {
        return None;
    }
    let out = if is_wayland(h) && h.has("grim") {
        h.run(&["grim", "-g", &format!("{l},{t} {w}x{hh}"), "-t", "ppm", "-"])
    } else {
        h.run(&["import", "-window", "root", "-crop", &format!("{w}x{hh}+{l}+{t}"), "+repage", "ppm:-"])
    };
    out.filter(|o| o.code == 0).and_then(|o| parse_ppm(&o.stdout))
}

// ------------------------------------------------------------------ input

/// A key's name (`uefn_window_key`) as an X keysym.
pub fn keysym(key: &str) -> String {
    let named = match key {
        "Enter" => "Return",
        "Escape" | "Esc" => "Escape",
        "Backspace" => "BackSpace",
        " " | "Space" => "space",
        "ArrowLeft" => "Left",
        "ArrowUp" => "Up",
        "ArrowRight" => "Right",
        "ArrowDown" => "Down",
        "PageUp" => "Page_Up",
        "PageDown" => "Page_Down",
        "Shift" => "Shift_L",
        "Control" => "Control_L",
        "Alt" => "Alt_L",
        "Meta" => "Super_L",
        "CapsLock" => "Caps_Lock",
        other => other,
    };
    named.to_string()
}

fn pointer_at(h: &dyn Host) -> Result<Option<(String, String)>, String> {
    let loc = xdotool(h, &["getmouselocation", "--shell"])?;
    let get = |k: &str| loc.split_whitespace().find_map(|t| t.strip_prefix(k).map(str::to_string));
    Ok(get("X=").zip(get("Y=")))
}

/// The person's pointer and window back.
fn give_back(h: &dyn Host, pointer: Option<(String, String)>, had: &str, xid: i64) {
    if let Some((x, y)) = pointer {
        let _ = xdotool(h, &["mousemove", &x, &y]);
    }
    if !had.is_empty() && had != xid.to_string() {
        let _ = xdotool(h, &["windowactivate", had]);
    }
}

/// Polls `gone` every 0.1 s for `seconds`, then once more (`_wait_closed`).
fn wait_closed(h: &dyn Host, gone: &dyn Fn() -> bool, seconds: f64) -> bool {
    // ponytail: counts polls rather than reading a clock, so a slow lookup stretches the wait.
    for _ in 0..(seconds * 10.0) as usize {
        if gone() {
            return true;
        }
        h.sleep(0.1);
    }
    gone()
}

/// `_x11_click`: a real XTest click on a popup's button (Enter after it for the default
/// button when the popup stayed), then the person's pointer and window back.
fn x11_click(h: &dyn Host, xid: i64, popup: &Row, nx: f64, ny: f64, primary: bool) -> Result<(), String> {
    let rect = &popup["rect"];
    let x = side(rect, "left") + (nx * f64::from(side(rect, "width"))).round() as i32;
    let y = side(rect, "top") + (ny * f64::from(side(rect, "height"))).round() as i32;
    let pointer = pointer_at(h)?;
    let had = xdotool(h, &["getactivewindow"])?.trim().to_string();
    let gone = || find_app_popup(h, xid).is_none();
    let id = xid.to_string();
    let clicked = (|| -> Result<(), String> {
        xdotool(h, &["windowactivate", &id])?;
        h.sleep(0.15);
        xdotool(h, &["mousemove", &x.to_string(), &y.to_string(), "click", "1"])?;
        if !wait_closed(h, &gone, 1.5) && primary {
            xdotool(h, &["key", "Return"])?;
            wait_closed(h, &gone, 1.5);
        }
        Ok(())
    })();
    // Python re-activates the window it found even when it was the popup itself.
    if let Some((px, py)) = pointer {
        let _ = xdotool(h, &["mousemove", &px, &py]);
    }
    if !had.is_empty() {
        let _ = xdotool(h, &["windowactivate", &had]);
    }
    clicked
}

fn uefn_rect(h: &dyn Host, xid: i64) -> Option<[i32; 4]> {
    uefn_windows(h).into_iter().find(|w| w.xid == xid).map(|w| w.rect)
}

/// `uefn_window_click` on X11: a real click inside the window, the pointer put back.
pub fn click(h: &dyn Host, xid: i64, nx: f64, ny: f64, button: i64, dbl: bool) -> Result<(), String> {
    let rect = uefn_rect(h, xid).ok_or_else(|| format!("UEFN window {xid} not found"))?;
    let (x, y) = super::map_norm_to_screen(rect, nx, ny);
    let which = match button {
        1 => "2",
        2 => "3",
        _ => "1",
    };
    let pointer = pointer_at(h)?;
    let had = xdotool(h, &["getactivewindow"])?.trim().to_string();
    let (x, y) = (x.to_string(), y.to_string());
    let mut argv = vec!["mousemove", x.as_str(), y.as_str(), "click"];
    if dbl {
        argv.extend(["--repeat", "2"]);
    }
    argv.push(which);
    let done = xdotool(h, &argv).map(|_| ());
    give_back(h, pointer, &had, xid);
    done
}

/// `uefn_window_key` on X11: the window gets the keyboard for one key, then gives it back.
pub fn key(h: &dyn Host, xid: i64, name: &str) -> Result<(), String> {
    let had = xdotool(h, &["getactivewindow"])?.trim().to_string();
    let id = xid.to_string();
    let done = xdotool(h, &["windowactivate", &id]).and_then(|_| {
        h.sleep(0.15);
        xdotool(h, &["key", &keysym(name)]).map(|_| ())
    });
    give_back(h, None, &had, xid);
    done
}

// ------------------------------------------------------------------ UEFN popups

/// `_x11_popups`: UEFN's windows besides the editor; a modal one holds the editor.
pub fn list_uefn_popups(h: &dyn Host) -> Vec<Row> {
    let windows = uefn_windows(h);
    let blocked = windows.iter().any(|w| w.modal);
    windows
        .iter()
        .filter(|w| w.title.trim().to_lowercase() != MAIN_TITLE && w.sized())
        .filter_map(|w| {
            json!({"hwnd": w.xid, "title": w.title, "rect": rect_row(w.rect), "blocking": blocked,
                   "dialog": w.transient_for != 0 || w.modal, "enabled": true})
            .as_object()
            .cloned()
        })
        .collect()
}

pub fn describe_uefn_popup(h: &dyn Host, popup: &Row) -> (Row, Option<Picture>) {
    let picture = grab(h, &popup["rect"]);
    let buttons = picture.as_ref().map(images::find_buttons).unwrap_or_default();
    let mut out = popup.clone();
    out.insert("buttons".into(), Value::Array(buttons.iter().enumerate().map(|(i, b)| b.row(i + 1)).collect()));
    if let Some((press, label)) = known_rule(popup["title"].as_str().unwrap_or_default(), &buttons) {
        out.insert("known".into(), json!({"press": press, "label": label}));
    }
    (out, picture.map(|p| images::annotate(&p, &buttons)))
}

fn find_uefn_popup(h: &dyn Host, xid: i64) -> Option<Row> {
    list_uefn_popups(h).into_iter().find(|p| hwnd_of(p) == xid)
}

/// `press_button` → `_press_x11`.
pub fn press_uefn_button(h: &dyn Host, xid: i64, n: i64, marked: impl FnOnce()) -> Value {
    let Some(popup) = find_uefn_popup(h, xid) else {
        return json!({"ok": false, "error": format!("no UEFN popup {xid} on screen (uefn_popups lists them)")});
    };
    let title = popup["title"].as_str().unwrap_or_default().to_string();
    let buttons = grab(h, &popup["rect"]).as_ref().map(images::find_buttons).unwrap_or_default();
    if n < 1 || n as usize > buttons.len() {
        return json!({"ok": false, "error": format!("button {n} not found; this popup shows {}", buttons.len()), "title": title});
    }
    let b = &buttons[n as usize - 1];
    if let Err(e) = x11_click(h, xid, &popup, b.nx, b.ny, b.primary) {
        return json!({"ok": false, "error": e, "title": title});
    }
    let mut closed = false;
    for _ in 0..20 {
        if find_uefn_popup(h, xid).is_none() {
            closed = true;
            break;
        }
        h.sleep(0.1);
    }
    if closed && matches!(title.trim().to_lowercase().as_str(), "data loss warning" | "verse validation errors") {
        marked();
    }
    let open: Vec<Value> = list_uefn_popups(h).into_iter().map(|p| p["title"].clone()).collect();
    json!({"ok": true, "title": title, "pressed": n, "closed": closed, "open_popups": open})
}

// ------------------------------------------------------------------ the Save prompt

/// `_dismiss_x11`: Enter on a Save prompt (or, with `allow_bare_enter`, on UEFN's owned
/// window), sent only once that window really has the keyboard.
pub fn dismiss_save_modal(h: &dyn Host, allow_bare_enter: bool) -> Value {
    let windows = uefn_windows(h);
    let mut base = json!({"ok": true, "uefn_windows": windows.len(), "clicked": false, "sent_enter": false});
    let target = match windows.iter().find(|w| popups::is_save_dialog_title(&w.title)) {
        Some(w) => w,
        None if allow_bare_enter && !windows.is_empty() => windows.iter().find(|w| w.transient_for != 0).unwrap_or(&windows[0]),
        None => {
            base["reason"] = json!("no save dialog");
            return base;
        }
    };
    let id = target.xid.to_string();
    let sent = (|| -> Result<bool, String> {
        let had = xdotool(h, &["getactivewindow"])?.trim().to_string();
        let sent = (|| -> Result<bool, String> {
            xdotool(h, &["windowactivate", &id])?;
            h.sleep(0.15);
            if xdotool(h, &["getactivewindow"])?.trim() != id {
                return Ok(false);
            }
            xdotool(h, &["key", "Return"])?;
            Ok(true)
        })();
        if !had.is_empty() && had != id {
            let _ = xdotool(h, &["windowactivate", &had]);
        }
        sent
    })();
    match sent {
        Err(e) => json!({"ok": false, "error": e, "clicked": false}),
        Ok(false) => {
            base["method"] = json!("enter_foreground_denied");
            base["window_title"] = json!(target.title);
            base
        }
        Ok(true) => {
            base["sent_enter"] = json!(true);
            base["method"] = json!("enter_xtest");
            base["window_title"] = json!(target.title);
            base
        }
    }
}

// ------------------------------------------------------------------ other apps

/// `app_names`: the known exes, or on Linux any other program name as itself.
fn app_names(app: &str) -> Vec<String> {
    let names = exe_names(app);
    let key = app.trim().to_lowercase();
    if names.is_empty() && !key.is_empty() {
        return vec![key];
    }
    names
}

/// `_linux_pids`: pid → the program name it matched (comm or argv[0], `.exe` dropped).
fn app_pids(h: &dyn Host, names: &[String]) -> Vec<(u32, String)> {
    let drop_exe = |n: &str| n.strip_suffix(".exe").unwrap_or(n).to_string();
    let wanted: Vec<String> = names.iter().map(|n| drop_exe(n)).collect();
    let mut out = Vec::new();
    for p in h.procs() {
        // Both separators: Wine's argv[0] is a Windows path.
        let argv0 = drop_exe(&base_name(&p.argv0));
        let comm = p.comm.trim().to_lowercase();
        if let Some(hit) = [argv0, comm].into_iter().find(|n| wanted.contains(n)) {
            out.push((p.pid, hit));
        }
    }
    out
}

/// `_x11_top_windows`: X has no disabled windows, so a main window counts as disabled
/// while one of its app's windows is modal or transient.
fn top_windows(h: &dyn Host, pids: &[(u32, String)]) -> Vec<Top> {
    let wins: Vec<XWindow> = x11_windows(h).into_iter().filter(|w| pids.iter().any(|(p, _)| *p == w.pid)).collect();
    let modal_pids: Vec<u32> = wins.iter().filter(|w| w.modal || w.transient_for != 0).map(|w| w.pid).collect();
    wins.into_iter()
        .map(|w| Top {
            hwnd: w.xid,
            pid: w.pid,
            exe: pids.iter().find(|(p, _)| *p == w.pid).map(|(_, n)| n.clone()).unwrap_or_default(),
            title: w.title,
            cls: w.cls,
            owner: w.transient_for,
            enabled: w.transient_for != 0 || !modal_pids.contains(&w.pid),
            rect: rect_row(w.rect),
        })
        .collect()
}

pub fn list_app_popups(h: &dyn Host, app: &str) -> Vec<Row> {
    if is_wayland(h) {
        return Vec::new();
    }
    let pids = app_pids(h, &app_names(app));
    if pids.is_empty() {
        return Vec::new();
    }
    app_popup_rows(&top_windows(h, &pids))
}

/// X windows have no button controls: the buttons are the ones drawn in the capture.
fn drawn_buttons(h: &dyn Host, popup: &Row) -> (Vec<Button>, Option<Picture>) {
    let picture = grab(h, &popup["rect"]);
    (picture.as_ref().map(images::find_buttons_any).unwrap_or_default(), picture)
}

pub fn describe_app_popup(h: &dyn Host, popup: &Row) -> (Row, Option<Picture>) {
    let (buttons, picture) = drawn_buttons(h, popup);
    let mut out = popup.clone();
    let rows: Vec<Value> = buttons.iter().enumerate().map(|(i, b)| json!({"n": i + 1, "label": "", "nx": b.nx, "ny": b.ny, "primary": b.primary})).collect();
    out.insert("buttons".into(), Value::Array(rows));
    (out, picture.map(|p| images::annotate(&p, &buttons)))
}

fn find_app_popup(h: &dyn Host, xid: i64) -> Option<Row> {
    list_app_popups(h, "").into_iter().find(|p| hwnd_of(p) == xid)
}

/// `app_popups.press` on X11.
pub fn press_app_button(h: &dyn Host, xid: i64, n: i64) -> Value {
    if is_wayland(h) {
        return json!({"ok": false, "error": WAYLAND_REASON});
    }
    let Some(popup) = find_app_popup(h, xid) else {
        return json!({"ok": false, "error": format!("no app popup {xid} on screen (ducky_app_popups lists them)")});
    };
    let (buttons, _) = drawn_buttons(h, &popup);
    if n < 1 || n as usize > buttons.len() {
        return json!({"ok": false, "error": format!("button {n} not found; this popup shows {}", buttons.len()), "title": popup["title"]});
    }
    let b = &buttons[n as usize - 1];
    if let Err(e) = x11_click(h, xid, &popup, b.nx, b.ny, b.primary) {
        return json!({"ok": false, "error": e, "title": popup["title"]});
    }
    let closed = wait_closed(h, &|| find_app_popup(h, xid).is_none(), 2.0);
    let app = popup["app"].as_str().unwrap_or_default().to_string();
    let open: Vec<Value> = list_app_popups(h, &app).into_iter().map(|p| p["title"].clone()).collect();
    json!({"ok": true, "title": popup["title"], "app": app, "pressed": n, "label": "", "closed": closed, "open_popups": open})
}

pub fn press_lone_ok(h: &dyn Host, app: &str, save: impl FnMut(&Picture) -> String) -> Vec<Value> {
    popups::press_lone_ok_in(list_app_popups(h, app), |p| describe_app_popup(h, p), |xid| press_app_button(h, xid, 1), save)
}

// ------------------------------------------------------------------ clipboard

/// `win_clipboard.get_clipboard_text` on Linux: `wl-paste` on Wayland, else `xclip`.
pub fn clipboard_text(h: &dyn Host) -> String {
    let argv: &[&str] = if is_wayland(h) && h.has("wl-copy") {
        &["wl-paste", "--no-newline", "--type", "text/plain;charset=utf-8"]
    } else if h.env("DISPLAY").is_some_and(|d| !d.is_empty()) && h.has("xclip") {
        &["xclip", "-selection", "clipboard", "-t", "UTF8_STRING", "-o"]
    } else {
        return String::new();
    };
    stdout_of(h, argv).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::host::Recorder;
    use super::*;

    const UEFN: &str = "Z:\\home\\me\\Fortnite\\UnrealEditorFortnite-Win64-Shipping.exe";

    fn editor_and_prompt() -> Recorder {
        Recorder::default()
            .program("wmctrl")
            .program("xprop")
            .program("xdotool")
            .process(42, "UnrealEditorFort", UEFN)
            .process(7, "bash", "/bin/bash")
            .answer("wmctrl -lpG", "0x03c00003  0 42   0    0    1920 1080 box Unreal Editor for Fortnite\n0x03c00009  0 42   600  400  500  200  box Save Content\n0x01000001  0 7    0    0    800  600  box Terminal\n")
            .answer("xprop -id 0x03c00003", "WM_TRANSIENT_FOR:  not found.\n_NET_WM_STATE(ATOM) = \nWM_CLASS(STRING) = \"unrealeditorfortnite-win64-shipping.exe\", \"UnrealWindow\"\n")
            .answer("xprop -id 0x03c00009", "WM_TRANSIENT_FOR(WINDOW): window id # 0x3c00003\n_NET_WM_STATE(ATOM) = _NET_WM_STATE_MODAL\nWM_CLASS(STRING) = \"unrealeditorfortnite-win64-shipping.exe\", \"UnrealWindow\"\n")
    }

    #[test]
    fn windows_come_from_wmctrl_and_xprop() {
        let h = editor_and_prompt();
        let all = x11_windows(&h);
        assert_eq!(all.len(), 3);
        assert_eq!(all[1], XWindow { xid: 0x03c0_0009, pid: 42, title: "Save Content".into(), cls: "UnrealWindow".into(), transient_for: 0x03c0_0003, modal: true, rect: [600, 400, 1100, 600] });
        assert_eq!(uefn_pids(&h), vec![42]);
        assert_eq!(uefn_windows(&h).len(), 2);
    }

    #[test]
    fn minimized_windows_are_left_out() {
        let h = Recorder::default().program("wmctrl").program("xprop").answer("wmctrl -lpG", "0x10  0 1  0 0 10 10 box A\n").answer("xprop -id 0x10", "_NET_WM_STATE(ATOM) = _NET_WM_STATE_HIDDEN\n");
        assert!(x11_windows(&h).is_empty());
    }

    #[test]
    fn uefn_popups_skip_the_editor_and_a_modal_blocks() {
        let rows = list_uefn_popups(&editor_and_prompt());
        assert_eq!(rows.len(), 1);
        assert_eq!(Value::Object(rows[0].clone()), json!({"hwnd": 0x03c0_0009, "title": "Save Content", "rect": rect_row([600, 400, 1100, 600]), "blocking": true, "dialog": true, "enabled": true}));
    }

    #[test]
    fn save_prompt_gets_enter_once_it_has_the_keyboard() {
        let id = 0x03c0_0009.to_string();
        let h = editor_and_prompt().answer("xdotool getactivewindow", format!("{id}\n"));
        let out = dismiss_save_modal(&h, false);
        assert_eq!(out, json!({"ok": true, "uefn_windows": 2, "clicked": false, "sent_enter": true, "method": "enter_xtest", "window_title": "Save Content"}));
        let calls = h.calls();
        assert!(calls.contains(&format!("xdotool windowactivate {id}")));
        assert!(calls.contains(&"xdotool key Return".to_string()));
    }

    #[test]
    fn save_prompt_without_the_keyboard_is_left_alone() {
        let h = editor_and_prompt().answer("xdotool getactivewindow", "99\n");
        let out = dismiss_save_modal(&h, false);
        assert_eq!(out["method"], json!("enter_foreground_denied"));
        assert!(!h.calls().contains(&"xdotool key Return".to_string()));
        assert_eq!(h.calls().last().map(String::as_str), Some("xdotool windowactivate 99"));
    }

    #[test]
    fn no_save_prompt_and_no_xdotool() {
        let h = Recorder::default();
        assert_eq!(dismiss_save_modal(&h, true), json!({"ok": true, "uefn_windows": 0, "clicked": false, "sent_enter": false, "reason": "no save dialog"}));
        let h = Recorder { programs: vec!["wmctrl".into(), "xprop".into()], ..editor_and_prompt() };
        assert_eq!(dismiss_save_modal(&h, false), json!({"ok": false, "error": XDOTOOL_MISSING, "clicked": false}));
    }

    #[test]
    fn clicks_and_keys_put_the_pointer_and_window_back() {
        let h = editor_and_prompt().answer("xdotool getmouselocation", "X=5\nY=6\nSCREEN=0\nWINDOW=1\n").answer("xdotool getactivewindow", "77\n");
        click(&h, 0x03c0_0003, 0.5, 0.5, 2, true).expect("clicked");
        let calls = h.calls();
        assert!(calls.contains(&"xdotool mousemove 959 539 click --repeat 2 3".to_string()));
        assert!(calls.ends_with(&["xdotool mousemove 5 6".to_string(), "xdotool windowactivate 77".to_string()]));
        key(&h, 0x03c0_0003, "ArrowUp").expect("pressed");
        assert!(h.calls().contains(&"xdotool key Up".to_string()));
        assert!(click(&h, 1234, 0.5, 0.5, 0, false).is_err());
    }

    #[test]
    fn app_popups_are_off_on_wayland() {
        let h = editor_and_prompt().var("WAYLAND_DISPLAY", "wayland-0");
        assert!(list_app_popups(&h, "uefn").is_empty());
        assert_eq!(press_app_button(&h, 1, 1), json!({"ok": false, "error": WAYLAND_REASON}));
    }

    #[test]
    fn app_popups_name_programs_and_hold_the_main_window() {
        let h = editor_and_prompt().process(9, "krita", "/usr/bin/krita");
        let rows = list_app_popups(&h, "uefn");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["app"], json!("unrealeditorfortnite-win64-shipping"));
        assert_eq!(rows[0]["blocking"], json!(true));
        assert_eq!(rows[0]["main_title"], json!("Unreal Editor for Fortnite"));
        assert_eq!(app_names("krita"), vec!["krita".to_string()]);
        assert_eq!(app_pids(&h, &app_names("krita")), vec![(9, "krita".to_string())]);
    }

    #[test]
    fn clipboard_uses_wl_paste_then_xclip() {
        let wayland = Recorder::default().var("WAYLAND_DISPLAY", "w").program("wl-copy").program("wl-paste").answer("wl-paste", "hi");
        assert_eq!(clipboard_text(&wayland), "hi");
        let x = Recorder::default().var("DISPLAY", ":0").program("xclip").answer("xclip -selection clipboard", "there");
        assert_eq!(clipboard_text(&x), "there");
        assert_eq!(clipboard_text(&Recorder::default()), "");
    }

    #[test]
    fn screen_grabs_read_ppm() {
        let mut ppm = b"P6\n# a comment\n2 1\n255\n".to_vec();
        ppm.extend([1, 2, 3, 4, 5, 6]);
        let h = Recorder::default().program("import").answer("import -window root -crop 2x1+3+4", ppm.clone());
        let p = grab(&h, &rect_row([3, 4, 5, 5])).expect("a picture");
        assert_eq!((p.width, p.height, p.rgb), (2, 1, vec![1, 2, 3, 4, 5, 6]));
        assert!(parse_ppm(b"P6\n2 1\n255\n\x01").is_none());
        assert!(grab(&h, &rect_row([0, 0, 0, 0])).is_none());
    }

    #[test]
    fn xprop_and_keysyms() {
        assert_eq!(parse_xprop("WM_TRANSIENT_FOR(WINDOW): window id # 0x1a\nWM_CLASS(STRING) = \"a\", \"B\""), (0x1a, false, false, "B".into()));
        assert_eq!(keysym("Enter"), "Return");
        assert_eq!(keysym("F5"), "F5");
        assert_eq!(keysym("a"), "a");
    }
}
