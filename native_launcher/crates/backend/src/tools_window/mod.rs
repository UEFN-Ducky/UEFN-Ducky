//! The window tools (`backend/tools/core/system.py`): UEFN's windows (capture, click, key),
//! its popups, other apps' popups, UEFN's Save prompt and the clipboard.
//!
//! One set of tools on every system; `sys` is where each one touches the system:
//! Win32 on Windows (`win.rs`, `popups.rs`), X11 helper programs on Linux (`x11.rs`),
//! and on macOS the answers Python gives there (`mac.rs`).

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub mod guard;
pub mod host;
pub mod images;
pub mod mac;
pub mod popups;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub mod spotlight;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub mod view_image;
#[cfg(windows)]
pub(crate) mod win;
pub mod x11;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
use std::collections::HashMap;

/// A window id: an HWND on Windows, an X window id on Linux.
pub type Hwnd = i64;

/// One UEFN top-level window, with its rect row (`{}` when hidden).
pub struct Win {
    pub hwnd: Hwnd,
    pub title: String,
    pub owned: bool,
    pub rect: serde_json::Value,
}

/// `_NAMED_VK`: a key's name → its virtual key.
pub fn named_vk(key: &str) -> Option<u16> {
    let vk = match key {
        "Enter" => 0x0D,
        "Tab" => 0x09,
        "Backspace" => 0x08,
        "Escape" | "Esc" => 0x1B,
        " " | "Space" => 0x20,
        "ArrowLeft" => 0x25,
        "ArrowUp" => 0x26,
        "ArrowRight" => 0x27,
        "ArrowDown" => 0x28,
        "Delete" => 0x2E,
        "Home" => 0x24,
        "End" => 0x23,
        "PageUp" => 0x21,
        "PageDown" => 0x22,
        "Shift" => 0x10,
        "Control" => 0x11,
        "Alt" => 0x12,
        "Meta" => 0x5B,
        "CapsLock" => 0x14,
        _ => {
            let n: u16 = key.strip_prefix('F')?.parse().ok()?;
            return (1..=24).contains(&n).then_some(0x70 + n - 1);
        }
    };
    Some(vk)
}

/// `map_norm_to_screen`: 0..1 of a `[left, top, right, bottom]` box to a screen point.
pub fn map_norm_to_screen([l, t, r, b]: [i32; 4], nx: f64, ny: f64) -> (i32, i32) {
    let (nx, ny) = (nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0));
    (l + (nx * f64::from((r - l - 1).max(0))) as i32, t + (ny * f64::from((b - t - 1).max(0))) as i32)
}

/// Whether `name` is one of these tools on this system.
pub fn runs_here(name: &str) -> bool {
    table().contains_key(name)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn table() -> HashMap<&'static str, crate::tools::Run> {
    HashMap::new()
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use live::table;

/// Where the tools touch Windows.
#[cfg(windows)]
mod sys {
    use serde_json::Value;

    use super::popups;
    use super::win;
    use super::{Hwnd, Win};
    use crate::sandbox::capture::Picture;

    pub use popups::{describe_app_popup, describe_uefn_popup, dismiss_save_modal, list_app_popups, list_uefn_popups, press_lone_ok, uefn_pids};

    pub fn away() -> Option<Value> {
        None
    }
    pub fn windows() -> Vec<Win> {
        popups::uefn_windows().into_iter().map(|w| Win { hwnd: w.hwnd as Hwnd, rect: popups::rect_of(w.hwnd), title: w.title, owned: w.owned }).collect()
    }
    pub fn grab_screen(bounds: [i32; 4]) -> Option<Picture> {
        win::grab_screen(bounds)
    }
    pub fn click(hwnd: Hwnd, nx: f64, ny: f64, button: i64, dbl: bool) -> Result<(), String> {
        let hwnd = hwnd as win::Hwnd;
        win::pointer(hwnd, if dbl { "dblclick" } else { "down" }, nx, ny, button);
        if !dbl {
            win::pointer(hwnd, "up", nx, ny, button);
        }
        Ok(())
    }
    pub fn key(hwnd: Hwnd, key: &str) -> Result<(), String> {
        win::key(hwnd as win::Hwnd, key, true);
        win::key(hwnd as win::Hwnd, key, false);
        Ok(())
    }
    pub fn press_uefn_button(hwnd: Hwnd, n: i64, marked: impl FnOnce()) -> Value {
        popups::press_uefn_button(hwnd as win::Hwnd, n, marked)
    }
    pub fn press_app_button(hwnd: Hwnd, n: i64) -> Value {
        popups::press_app_button(hwnd as win::Hwnd, n)
    }
    pub fn clipboard_text() -> String {
        win::clipboard_text()
    }
}

/// Where the tools touch Linux: X11 through its helper programs.
#[cfg(target_os = "linux")]
mod sys {
    use serde_json::Value;

    use super::host::System;
    use super::popups::{rect_row, Row};
    use super::x11;
    use super::{Hwnd, Win};
    use crate::sandbox::capture::Picture;

    pub fn away() -> Option<Value> {
        None
    }
    pub fn windows() -> Vec<Win> {
        x11::uefn_windows(&System).into_iter().map(|w| Win { hwnd: w.xid, owned: w.transient_for != 0, rect: rect_row(w.rect), title: w.title }).collect()
    }
    pub fn grab_screen([l, t, r, b]: [i32; 4]) -> Option<Picture> {
        x11::grab(&System, &rect_row([l, t, r, b]))
    }
    pub fn click(hwnd: Hwnd, nx: f64, ny: f64, button: i64, dbl: bool) -> Result<(), String> {
        x11::click(&System, hwnd, nx, ny, button, dbl)
    }
    pub fn key(hwnd: Hwnd, key: &str) -> Result<(), String> {
        x11::key(&System, hwnd, key)
    }
    pub fn list_uefn_popups() -> Vec<Row> {
        x11::list_uefn_popups(&System)
    }
    pub fn describe_uefn_popup(popup: &Row) -> (Row, Option<Picture>) {
        x11::describe_uefn_popup(&System, popup)
    }
    pub fn press_uefn_button(hwnd: Hwnd, n: i64, marked: impl FnOnce()) -> Value {
        x11::press_uefn_button(&System, hwnd, n, marked)
    }
    pub fn uefn_pids() -> Vec<u32> {
        x11::uefn_pids(&System)
    }
    pub fn list_app_popups(app: &str) -> Vec<Row> {
        x11::list_app_popups(&System, app)
    }
    pub fn describe_app_popup(popup: &Row) -> (Row, Option<Picture>) {
        x11::describe_app_popup(&System, popup)
    }
    pub fn press_app_button(hwnd: Hwnd, n: i64) -> Value {
        x11::press_app_button(&System, hwnd, n)
    }
    pub fn press_lone_ok(app: &str, save: impl FnMut(&Picture) -> String) -> Vec<Value> {
        x11::press_lone_ok(&System, app, save)
    }
    pub fn dismiss_save_modal(allow_bare_enter: bool) -> Value {
        x11::dismiss_save_modal(&System, allow_bare_enter)
    }
    pub fn clipboard_text() -> String {
        x11::clipboard_text(&System)
    }
}

/// Where the tools touch macOS: UEFN is not there, and app popups have no reader.
#[cfg(target_os = "macos")]
mod sys {
    use serde_json::{json, Value};

    use super::host::System;
    use super::mac;
    use super::popups::Row;
    use super::{Hwnd, Win};
    use crate::sandbox::capture::Picture;

    pub fn away() -> Option<Value> {
        Some(mac::uefn_on_pc())
    }
    pub fn windows() -> Vec<Win> {
        Vec::new()
    }
    pub fn grab_screen(_bounds: [i32; 4]) -> Option<Picture> {
        None
    }
    pub fn click(_hwnd: Hwnd, _nx: f64, _ny: f64, _button: i64, _dbl: bool) -> Result<(), String> {
        Err(mac::uefn_on_pc()["error"].as_str().unwrap_or_default().to_string())
    }
    pub fn key(hwnd: Hwnd, _key: &str) -> Result<(), String> {
        click(hwnd, 0.0, 0.0, 0, false)
    }
    pub fn list_uefn_popups() -> Vec<Row> {
        Vec::new()
    }
    pub fn describe_uefn_popup(popup: &Row) -> (Row, Option<Picture>) {
        (popup.clone(), None)
    }
    pub fn press_uefn_button(_hwnd: Hwnd, _n: i64, _marked: impl FnOnce()) -> Value {
        mac::uefn_on_pc()
    }
    pub fn uefn_pids() -> Vec<u32> {
        Vec::new()
    }
    pub fn list_app_popups(_app: &str) -> Vec<Row> {
        Vec::new()
    }
    pub fn describe_app_popup(popup: &Row) -> (Row, Option<Picture>) {
        (popup.clone(), None)
    }
    pub fn press_app_button(_hwnd: Hwnd, _n: i64) -> Value {
        json!({"ok": false, "error": mac::MAC_REASON})
    }
    pub fn press_lone_ok(_app: &str, _save: impl FnMut(&Picture) -> String) -> Vec<Value> {
        Vec::new()
    }
    pub fn dismiss_save_modal(_allow_bare_enter: bool) -> Value {
        mac::dismiss_save_modal()
    }
    pub fn clipboard_text() -> String {
        mac::clipboard_text(&System)
    }
}

/// A screenshot with no chat: `/tool-captures/<name>` on the page's port, signed
/// (`known::signed_path`) so the macOS and Linux window's `<img>` passes the guard; plain
/// with no secret file.
fn tool_capture_url(port: i64, name: &str, secret: Option<&str>) -> String {
    format!("http://127.0.0.1:{port}{}", crate::sources::known::signed_path_with(secret, "tool-captures", name, name))
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod live {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use base64::Engine;
    use regex::RegexBuilder;
    use serde_json::{json, Value};

    use super::images;
    use super::{sys, Hwnd, Win};
    use crate::sandbox::capture::{png, picture_name, Picture};
    use crate::tools::core::{arg_bool, arg_int, arg_str, error, text, tool_json};
    use crate::tools::Run;

    const POPUPS_S: f64 = 20.0;
    const POPUPS_LATE: &str = "UEFN's windows did not answer within 20 s: its editor thread is busy. Try uefn_window_list, then uefn_window_capture on the popup.";
    const POPUP_CAPTURE_S: f64 = 6.0;
    const KEEP_TOOL_CAPTURES: usize = 40;

    pub fn table() -> HashMap<&'static str, Run> {
        HashMap::from([
            ("uefn_window_capture", (|args, who| Box::pin(uefn_window_capture(args, who))) as Run),
            ("uefn_window_click", |args, who| Box::pin(uefn_window_click(args, who))),
            ("uefn_window_key", |args, who| Box::pin(uefn_window_key(args, who))),
            ("uefn_popups", |args, who| Box::pin(uefn_popups(args, who))),
            ("uefn_popup_press", |args, who| Box::pin(uefn_popup_press(args, who))),
            ("ducky_app_popups", |args, who| Box::pin(ducky_app_popups(args, who))),
            ("ducky_app_popup_press", |args, who| Box::pin(ducky_app_popup_press(args, who))),
            ("dismiss_uefn_modal", |args, who| Box::pin(dismiss_uefn_modal(args, who))),
            ("clipboard_get_text", |args, who| Box::pin(clipboard_get_text(args, who))),
            ("view_image", |args, who| Box::pin(super::view_image::view_image(args, who))),
        ])
    }

    async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        tokio::task::spawn_blocking(work).await.ok()
    }

    /// The tool's JSON answer, or what went wrong running it.
    fn json_answer(tool: &str, out: Option<Value>, args: &Value) -> Value {
        match out {
            Some(v) => text(tool_json(&v, arg_bool(args, "pretty"))),
            None => error(tool, "the window work stopped"),
        }
    }

    // ------------------------------------------------------------ captures

    fn now() -> (i64, f64) {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        (t.as_secs() as i64, t.as_secs_f64())
    }

    fn hex8() -> String {
        crate::api::uuid4().replace('-', "").chars().take(8).collect()
    }

    #[allow(clippy::disallowed_methods)] // inside spawn_blocking, as save_capture
    fn prune(dir: &Path, keep: usize) {
        let Ok(read) = std::fs::read_dir(dir) else { return };
        let mut files: Vec<(SystemTime, PathBuf)> = read.flatten().filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).filter(|(_, p)| p.extension().is_some_and(|x| x == "png")).collect();
        files.sort();
        let extra = files.len().saturating_sub(keep);
        for (_, path) in files.into_iter().take(extra) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// `save_capture_for_agents`, else `save_tool_capture_png` (no chat bound to the call).
    #[allow(clippy::disallowed_methods)] // every caller runs it inside spawn_blocking
    pub(super) fn save_capture(bytes: &[u8], prefix: &str, conv_id: &str) -> Result<Value, String> {
        let name = picture_name(prefix, now().0, &hex8());
        let (dir, url) = if conv_id.is_empty() {
            let port = crate::workflows::nodes::files::page_port(&crate::app_data_dir());
            let url = super::tool_capture_url(port, &name, crate::local_secret().as_deref());
            (crate::app_data_dir().join("tool_captures"), url)
        } else {
            let dir = crate::app_data_dir().join("chats").join("projects").join(crate::store::plans::ONE_LIST_PROJECT).join("conversations").join(conv_id).join("attachments");
            (dir, crate::sandbox::attachment_url(conv_id, &name))
        };
        std::fs::create_dir_all(&dir).map_err(|e| format!("Screenshot was not saved: {e}"))?;
        let path = dir.join(&name);
        std::fs::write(&path, bytes).map_err(|e| format!("Screenshot was not saved: {e}"))?;
        if conv_id.is_empty() {
            prune(&dir, KEEP_TOOL_CAPTURES);
        }
        let path = path.to_string_lossy().into_owned();
        Ok(json!({"ok": true, "path": path, "filename": name, "conv_id": conv_id, "media_url": url,
                  "bytes": bytes.len(), "format": "png", "capture_path": path}))
    }

    /// `_window_mcp`: the JSON, plus the picture as the model sees it (`model_picture`).
    fn with_picture(result: &Value, picture: Option<(&Picture, &[u8])>, args: &Value) -> Value {
        let body = text(tool_json(result, arg_bool(args, "pretty")));
        let Some((p, raw)) = picture.filter(|_| result["path"].as_str().is_some_and(|s| !s.is_empty())) else { return body };
        let data = base64::engine::general_purpose::STANDARD.encode(images::model_png(p, raw));
        json!({"content": [body["content"][0], {"type": "image", "data": data, "mimeType": "image/png"}], "isError": false})
    }

    fn conv_of(who: &Value) -> String {
        who.get("conv_id").and_then(Value::as_str).unwrap_or_default().to_string()
    }

    // ------------------------------------------------------------ UEFN windows

    /// `_resolve`: a listed UEFN window by hwnd, by title, or the editor itself.
    fn resolve(hwnd: Hwnd, title_regex: &str) -> Value {
        let windows = sys::windows();
        let row = |w: &Win| json!({"ok": true, "hwnd": w.hwnd, "title": w.title, "rect": w.rect, "owned": w.owned});
        if hwnd != 0 {
            return windows.iter().find(|w| w.hwnd == hwnd).map(row).unwrap_or_else(|| {
                json!({"ok": false, "fail": "not_found", "error": format!("UEFN window {hwnd} not found: call uefn_window_list again, or pass no hwnd for the editor")})
            });
        }
        if !title_regex.trim().is_empty() {
            let Ok(pat) = RegexBuilder::new(title_regex).case_insensitive(true).build() else {
                return json!({"ok": false, "error": format!("bad title regex: {title_regex}")});
            };
            return windows.iter().find(|w| pat.is_match(&w.title)).map(row).unwrap_or_else(|| json!({"ok": false, "fail": "not_found", "error": "no UEFN window matched", "title_regex": title_regex}));
        }
        // The first unowned window on screen, else the first unowned, else the first.
        let unowned: Vec<&Win> = windows.iter().filter(|w| !w.owned).collect();
        let main: Vec<&Win> = if unowned.is_empty() { windows.iter().collect() } else { unowned };
        let shown = main.iter().find(|w| w.rect["width"].as_i64().unwrap_or(0) > 0);
        shown.or(main.first()).map(|w| row(w)).unwrap_or_else(|| json!({"ok": false, "fail": "not_found", "error": "no UEFN window is open"}))
    }

    fn refuse_non_uefn(hwnd: Hwnd) -> Option<Value> {
        if resolve(hwnd, "")["ok"].as_bool() == Some(true) {
            return None;
        }
        Some(json!({"ok": false, "error": format!("window {hwnd} is not a UEFN editor window; uefn_window_click/key only drive UEFN. Never send input to the Fortnite client while it loads; once it is in play use fortnite_client_capture / fortnite_client_move.")}))
    }

    fn capture(hwnd: Hwnd, title_regex: String, conv: String) -> (Value, Option<(Picture, Vec<u8>)>) {
        if let Some(away) = sys::away() {
            return (away, None);
        }
        let found = resolve(hwnd, &title_regex);
        if found["ok"] == json!(false) {
            return (found, None);
        }
        let rect = &found["rect"];
        let side = |k: &str| rect[k].as_i64().unwrap_or(0) as i32;
        let bounds = [side("left"), side("top"), side("right"), side("bottom")];
        if bounds[2] <= bounds[0] || bounds[3] <= bounds[1] {
            return (json!({"ok": false, "fail": "not_found", "hwnd": found["hwnd"], "error": "window has no on-screen rect (minimized?): it can't be captured until it is shown"}), None);
        }
        let Some(picture) = sys::grab_screen(bounds) else {
            return (json!({"ok": false, "error": "the screen could not be read"}), None);
        };
        let bytes = png(&picture);
        match save_capture(&bytes, "uefn_window", &conv) {
            Err(message) => (json!({"ok": false, "fail": "error", "error": message}), None),
            Ok(saved) => (
                json!({"ok": true, "hwnd": found["hwnd"], "title": found["title"], "rect": rect, "path": saved["path"],
                       "capture_path": saved["capture_path"], "media_url": saved["media_url"], "bytes": saved["bytes"]}),
                Some((picture, bytes)),
            ),
        }
    }

    async fn uefn_window_capture(args: Value, who: Value) -> Value {
        let (hwnd, regex, conv) = (arg_int(&args, "hwnd").unwrap_or(0) as Hwnd, arg_str(&args, "title_regex"), conv_of(&who));
        match blocking(move || capture(hwnd, regex, conv)).await {
            Some((result, picture)) => with_picture(&result, picture.as_ref().map(|(p, b)| (p, b.as_slice())), &args),
            None => error("uefn_window_capture", "the window work stopped"),
        }
    }

    fn number(args: &Value, name: &str) -> f64 {
        match args.get(name) {
            Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
            Some(v) => v.as_f64().unwrap_or(0.0),
            None => 0.0,
        }
    }

    async fn uefn_window_click(args: Value, _who: Value) -> Value {
        let hwnd = arg_int(&args, "hwnd").unwrap_or(0) as Hwnd;
        let (nx, ny, button, dbl) = (number(&args, "nx"), number(&args, "ny"), arg_int(&args, "button").unwrap_or(0), arg_bool(&args, "dblclick"));
        let out = blocking(move || {
            if let Some(away) = sys::away() {
                return away;
            }
            if hwnd <= 0 {
                return json!({"ok": false, "error": "hwnd required"});
            }
            if let Some(refused) = refuse_non_uefn(hwnd) {
                return refused;
            }
            match sys::click(hwnd, nx, ny, button, dbl) {
                Ok(()) => json!({"ok": true, "hwnd": hwnd, "nx": nx, "ny": ny}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        })
        .await;
        json_answer("uefn_window_click", out, &args)
    }

    async fn uefn_window_key(args: Value, _who: Value) -> Value {
        let hwnd = arg_int(&args, "hwnd").unwrap_or(0) as Hwnd;
        let key = arg_str(&args, "key").trim().to_string();
        let out = blocking(move || {
            if let Some(away) = sys::away() {
                return away;
            }
            if hwnd <= 0 || key.is_empty() {
                return json!({"ok": false, "error": "hwnd and key required"});
            }
            if let Some(refused) = refuse_non_uefn(hwnd) {
                return refused;
            }
            match sys::key(hwnd, &key) {
                Ok(()) => json!({"ok": true, "hwnd": hwnd, "key": key}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        })
        .await;
        json_answer("uefn_window_key", out, &args)
    }

    // ------------------------------------------------------------ UEFN popups

    /// `command_in_window`: a listener command has waited on the editor 3 s or more.
    async fn command_in_window() -> bool {
        let health = crate::bridge::listener::listener().health(0.5).await.unwrap_or_default();
        health.get("in_window_sec").and_then(Value::as_f64).is_some_and(|s| s >= 3.0)
    }

    async fn uefn_popups(args: Value, who: Value) -> Value {
        let conv = conv_of(&who);
        let work = async move {
            let listed = blocking(sys::list_uefn_popups).await.unwrap_or_default();
            // One of UEFN's own dialogs holds the editor without disabling its main window.
            let any_blocking = listed.iter().any(|p| p["blocking"] == json!(true));
            let held = !any_blocking && command_in_window().await;
            let mut out = Vec::new();
            for mut popup in listed {
                if held && popup["dialog"] == json!(true) && popup["enabled"] == json!(true) {
                    popup.insert("blocking".into(), json!(true));
                }
                let (row, conv) = (popup.clone(), conv.clone());
                let described = blocking(move || {
                    let (mut info, numbered) = sys::describe_uefn_popup(&row);
                    if let Some(p) = numbered {
                        if let Ok(saved) = save_capture(&png(&p), "uefn_popup", &conv) {
                            info.insert("path".into(), saved["path"].clone());
                        }
                    }
                    Value::Object(info)
                });
                let fallback = || {
                    let mut late = popup.clone();
                    late.insert("capture".into(), json!("timed out: UEFN is not drawing (editor thread busy)"));
                    Value::Object(late)
                };
                out.push(match tokio::time::timeout(Duration::from_secs_f64(POPUP_CAPTURE_S), described).await {
                    Ok(Some(v)) => v,
                    _ => fallback(),
                });
            }
            json!({"ok": true, "count": out.len(), "popups": out})
        };
        let result = tokio::time::timeout(Duration::from_secs_f64(POPUPS_S), work).await.unwrap_or_else(|_| json!({"ok": false, "status": "timeout", "seconds": POPUPS_S, "error": POPUPS_LATE}));
        text(tool_json(&reorder(result), arg_bool(&args, "pretty")))
    }

    /// Python's key order: `{ok, popups, count}`.
    fn reorder(v: Value) -> Value {
        if v.get("popups").is_none() {
            return v;
        }
        json!({"ok": v["ok"], "popups": v["popups"], "count": v["count"]})
    }

    /// `mark_verse_skip`: the level opened past its Verse errors for these UEFN processes.
    #[allow(clippy::disallowed_methods)] // a press runs it inside spawn_blocking
    pub(super) fn mark_verse_skip() {
        let body = json!({"at": now().1, "uefn_pids": sys::uefn_pids()});
        let _ = std::fs::write(crate::app_data_dir().join("uefn_verse_skip.json"), body.to_string());
    }

    async fn uefn_popup_press(args: Value, _who: Value) -> Value {
        let (hwnd, n) = (arg_int(&args, "hwnd").unwrap_or(0) as Hwnd, arg_int(&args, "button").unwrap_or(0));
        let out = blocking(move || sys::press_uefn_button(hwnd, n, mark_verse_skip)).await;
        json_answer("uefn_popup_press", out, &args)
    }

    // ------------------------------------------------------------ other apps

    async fn ducky_app_popups(args: Value, who: Value) -> Value {
        let (app, lone, conv) = (arg_str(&args, "app"), arg_bool(&args, "press_lone_ok"), conv_of(&who));
        let out = blocking(move || {
            let save = |p: &Picture| save_capture(&png(p), "app_popup", &conv).map(|s| s["path"].as_str().unwrap_or_default().to_string()).unwrap_or_default();
            let pressed = if lone { sys::press_lone_ok(&app, save) } else { Vec::new() };
            let mut first: Option<Picture> = None;
            let listed: Vec<Value> = sys::list_app_popups(&app)
                .iter()
                .map(|p| {
                    let (mut info, numbered) = sys::describe_app_popup(p);
                    if let Some(pic) = numbered {
                        let path = save(&pic);
                        if !path.is_empty() {
                            info.insert("path".into(), json!(path));
                            first.get_or_insert(pic);
                        }
                    }
                    Value::Object(info)
                })
                .collect();
            let path = listed.iter().find_map(|p| p.get("path").cloned());
            let count = listed.len();
            let mut result = json!({"ok": true, "pressed": pressed, "popups": listed, "count": count});
            if let Some(path) = path {
                result["path"] = path;
            }
            (result, first)
        })
        .await;
        match out {
            Some((result, picture)) => {
                let raw = picture.as_ref().map(png).unwrap_or_default();
                with_picture(&result, picture.as_ref().map(|p| (p, raw.as_slice())), &args)
            }
            None => error("ducky_app_popups", "the window work stopped"),
        }
    }

    async fn ducky_app_popup_press(args: Value, _who: Value) -> Value {
        let (hwnd, n) = (arg_int(&args, "hwnd").unwrap_or(0) as Hwnd, arg_int(&args, "button").unwrap_or(0));
        let out = blocking(move || sys::press_app_button(hwnd, n)).await;
        json_answer("ducky_app_popup_press", out, &args)
    }

    // ------------------------------------------------------------ the rest

    async fn dismiss_uefn_modal(args: Value, _who: Value) -> Value {
        let out = blocking(|| sys::dismiss_save_modal(true)).await;
        json_answer("dismiss_uefn_modal", out, &args)
    }

    async fn clipboard_get_text(args: Value, _who: Value) -> Value {
        let out = blocking(|| json!({"ok": true, "text": sys::clipboard_text()})).await;
        json_answer("clipboard_get_text", out, &args)
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_capture_links_are_signed() {
        let sig = crate::sources::known::media_signature("s3cret", "tool-captures/shot_1_ab.png");
        assert_eq!(tool_capture_url(4199, "shot_1_ab.png", Some("s3cret")), format!("http://127.0.0.1:4199/tool-captures/~{sig}/shot_1_ab.png"));
        assert_eq!(tool_capture_url(4199, "shot_1_ab.png", None), "http://127.0.0.1:4199/tool-captures/shot_1_ab.png");
    }

    #[test]
    fn key_names_map_to_virtual_keys() {
        assert_eq!(named_vk("Enter"), Some(0x0D));
        assert_eq!(named_vk("Esc"), Some(0x1B));
        assert_eq!(named_vk("F1"), Some(0x70));
        assert_eq!(named_vk("F24"), Some(0x87));
        assert_eq!(named_vk("F25"), None);
        assert_eq!(named_vk("a"), None);
    }

    #[test]
    fn normalized_points_land_inside_the_box() {
        assert_eq!(map_norm_to_screen([100, 50, 301, 151], 0.5, 0.5), (200, 100));
        assert_eq!(map_norm_to_screen([100, 50, 301, 151], 2.0, -1.0), (300, 50));
        assert_eq!(map_norm_to_screen([0, 0, 0, 0], 0.5, 0.5), (0, 0));
    }
}
