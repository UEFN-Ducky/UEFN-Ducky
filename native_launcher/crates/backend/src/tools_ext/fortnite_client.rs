//! `uefn/fortnite_client.py`: the real Fortnite client a UEFN session launches. Find it,
//! wait for it, capture it, move the player.
//!
//! Nothing here touches a client that is still loading: focusing it and sending keys
//! mid-load hung its GPU and closed Fortnite. Capture and input wait until the client's
//! log says it is in play mode and has settled; the window is restored only when
//! minimized, never resized.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::Run;
use crate::tools_uefn::spec::{coerce, Arg, Ty};

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("fortnite_client_status", (|a, w| Box::pin(tool(a, w, Kind::Status))) as Run),
        ("fortnite_client_wait", |a, w| Box::pin(tool(a, w, Kind::Wait))),
        ("fortnite_client_capture", |a, w| Box::pin(tool(a, w, Kind::Capture))),
        ("fortnite_client_move", |a, w| Box::pin(tool(a, w, Kind::Move))),
    ])
}

const PLAYMODE: &str = "we are in playmode";
/// `_SETTLE_S`: seconds in play mode before capture or input.
const SETTLE_S: f64 = 15.0;
const KEYS: [&str; 4] = ["W", "A", "S", "D"];

#[derive(Clone, Copy)]
enum Kind {
    Status,
    Wait,
    Capture,
    Move,
}

async fn tool(args: Value, identity: Value, kind: Kind) -> Value {
    let (name, out) = match kind {
        Kind::Status => ("fortnite_client_status", Ok(client_status().await)),
        Kind::Wait => match float_arg(&args, "timeout", "120.0") {
            Ok(timeout) => ("fortnite_client_wait", Ok(client_wait(timeout).await)),
            Err(err) => ("fortnite_client_wait", Err(err)),
        },
        Kind::Capture => ("fortnite_client_capture", Ok(client_capture(conv_of(&identity)).await)),
        Kind::Move => {
            let key = coerce(&Arg { name: "key", ty: Ty::Str, nullable: false, default: Some("\"W\"") }, args.get("key"));
            let moved = match (key, float_arg(&args, "seconds", "1.5")) {
                (Ok(key), Ok(seconds)) => Ok(client_move(key.as_str().unwrap_or_default(), seconds, conv_of(&identity)).await),
                (Err(err), _) | (_, Err(err)) => Err(err),
            };
            ("fortnite_client_move", moved)
        }
    };
    let out = match out {
        Ok(Ok(value)) | Ok(Err(value)) => Ok(value),
        Err(err) => Err(err),
    };
    answer(name, out.map(|value| tool_json(&value, arg_bool(&args, "pretty"))))
}

fn float_arg(args: &Value, name: &'static str, default: &'static str) -> Result<f64, String> {
    coerce(&Arg { name, ty: Ty::Float, nullable: false, default: Some(default) }, args.get(name)).map(|v| v.as_f64().unwrap_or_default())
}

fn conv_of(identity: &Value) -> String {
    identity["conv_id"].as_str().unwrap_or_default().to_string()
}

fn now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

// ------------------------------------------------------------------ the client's log

fn client_log() -> PathBuf {
    PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("FortniteGame").join("Saved").join("Logs").join("FortniteGame.log")
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// The `[YYYY.MM.DD-HH.MM.SS` stamp a log line starts with, as Unix seconds (log stamps are UTC).
pub fn stamp_utc(line: &str) -> Option<f64> {
    let re = regex::Regex::new(r"^\[(\d{4})\.(\d{2})\.(\d{2})-(\d{2})\.(\d{2})\.(\d{2})").expect("a fixed pattern");
    let c = re.captures(line)?;
    let n = |i: usize| c[i].parse::<i64>().unwrap_or_default();
    Some((days_from_civil(n(1), n(2), n(3)) * 86_400 + n(4) * 3600 + n(5) * 60 + n(6)) as f64)
}

/// `gameplay_loaded_for`: seconds since the client logged play mode; None while it loads.
/// The log is new for every client start, so an earlier session never counts.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn gameplay_loaded_for_at(path: &std::path::Path, now: f64) -> Option<f64> {
    let mut reader = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw).ok()? == 0 {
            return None;
        }
        let line = String::from_utf8_lossy(&raw);
        if line.contains(PLAYMODE) {
            return Some(stamp_utc(&line).map_or(0.0, |logged| (now - logged).max(0.0)));
        }
    }
}

async fn gameplay_loaded_for() -> Option<f64> {
    tokio::task::spawn_blocking(|| gameplay_loaded_for_at(&client_log(), now_s())).await.ok().flatten()
}

// ------------------------------------------------------------------ the tools

/// `_client`: the one visible window titled "Fortnite" (never the editor or the launcher).
/// `Ok(None)`: no client is open.
fn client() -> Result<Option<(isize, String)>, String> {
    let hits = sys::clients()?;
    match hits.len() {
        0 => Ok(None),
        1 => Ok(hits.into_iter().next()),
        n => Err(format!("Expected exactly one visible Fortnite client window; found {n}")),
    }
}

fn the_client() -> Result<(isize, String), String> {
    client()?.ok_or_else(|| "Expected exactly one visible Fortnite client window; found 0".to_string())
}

/// `_require_gameplay`: in play mode, and settled.
async fn require_gameplay() -> Result<(), String> {
    let age = gameplay_loaded_for().await.ok_or("Fortnite is still loading (no play mode in its log yet): wait with fortnite_client_wait, do not send input")?;
    if age < SETTLE_S {
        tokio::time::sleep(Duration::from_secs_f64(SETTLE_S - age)).await;
    }
    Ok(())
}

/// `_focus`: restore only a minimized client (SW_RESTORE on a fullscreen one resizes its
/// swapchain), then foreground.
async fn focus(hwnd: isize) -> Result<(), String> {
    sys::restore_if_minimized(hwnd);
    if sys::foreground() != hwnd {
        sys::set_foreground(hwnd);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if sys::foreground() != hwnd {
        return Err("Fortnite could not receive foreground focus".into());
    }
    Ok(())
}

/// `_shot`: the client's pixels saved in the calling chat, as a `files` row.
async fn shot(hwnd: isize, label: &str, conv_id: &str) -> Result<Value, String> {
    let picture = tokio::task::spawn_blocking(move || crate::sandbox::capture::capture(hwnd as i64)).await.map_err(|e| e.to_string())??;
    let png = crate::sandbox::capture::png(&picture);
    let api = crate::bridge::island_host::app().filter(|_| !conv_id.is_empty()).ok_or("No chat to save the capture into")?;
    let saved = crate::sandbox::capture::save_png(api, conv_id, "fortnite_client", png).await;
    if saved["ok"] != true {
        return Err(saved["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("No chat to save the capture into").to_string());
    }
    let path = [&saved["path"], &saved["capture_path"]].into_iter().filter_map(Value::as_str).find(|p| !p.is_empty()).ok_or("The capture was not saved")?;
    Ok(json!({"kind": "image", "path": path, "name": label}))
}

/// Ok = the answer; Err = the answer too (a failure row), kept apart for `client_wait`.
type Answer = Result<Value, Value>;

fn failed(error: impl Into<String>) -> Value {
    json!({"ok": false, "error": error.into()})
}

pub async fn client_status() -> Answer {
    if let Some(away) = crate::panel_rest::editor_tools::uefn_on_pc() {
        return Err(away);
    }
    let (hwnd, title) = match client() {
        Ok(Some(found)) => found,
        // A status answer, not a failure: no play session has opened the client yet.
        Ok(None) => return Ok(json!({"ok": true, "running": false, "hint": "No Fortnite client is open. Start a play session in UEFN, then fortnite_client_wait."})),
        Err(error) => return Err(failed(error)),
    };
    let age = gameplay_loaded_for().await;
    Ok(json!({
        "ok": true, "running": true, "hwnd": hwnd, "title": title, "foreground": sys::foreground() == hwnd,
        "gameplay_loaded": age.is_some(), "loaded_for_s": age.map(|a| (a * 10.0).round() / 10.0),
    }))
}

pub async fn client_wait(timeout: f64) -> Answer {
    if let Some(away) = crate::panel_rest::editor_tools::uefn_on_pc() {
        return Err(away);
    }
    let deadline = Instant::now() + Duration::from_secs_f64(timeout.clamp(1.0, 120.0));
    let mut last = json!({});
    while Instant::now() < deadline {
        last = match client_status().await {
            Ok(status) | Err(status) => status,
        };
        if last["ok"] == true && last["loaded_for_s"].as_f64().unwrap_or(0.0) >= SETTLE_S {
            last["gameplay_verified"] = json!(false);
            return Ok(last);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Err(json!({
        "ok": false, "error": "Timed out waiting for the Fortnite client to load into play mode",
        "gameplay_loaded": last["gameplay_loaded"] == true, "last_status": last,
    }))
}

pub async fn client_capture(conv_id: String) -> Answer {
    if let Some(away) = crate::panel_rest::editor_tools::uefn_on_pc() {
        return Err(away);
    }
    let run = async {
        let (hwnd, title) = the_client()?;
        require_gameplay().await?;
        focus(hwnd).await?;
        let image = shot(hwnd, "Fortnite client", &conv_id).await?;
        Ok::<_, String>(json!({"ok": true, "title": title, "files": [image.clone()], "path": image["path"]}))
    };
    run.await.map_err(failed)
}

pub async fn client_move(key: &str, seconds: f64, conv_id: String) -> Answer {
    let name = key.trim().to_uppercase();
    if !KEYS.contains(&name.as_str()) {
        return Err(failed("Movement key must be W, A, S or D"));
    }
    if !(0.1..=3.0).contains(&seconds) {
        return Err(failed("Hold time must be between 0.1 and 3 seconds"));
    }
    if let Some(away) = crate::panel_rest::editor_tools::uefn_on_pc() {
        return Err(away);
    }
    let run = async {
        let (hwnd, _title) = the_client()?;
        require_gameplay().await?;
        focus(hwnd).await?;
        let before = shot(hwnd, "Before", &conv_id).await?;
        let vk = name.as_bytes()[0];
        let held = sys::send_scan_key(vk, false);
        let mut lost_focus = false;
        if held.is_ok() {
            let deadline = Instant::now() + Duration::from_secs_f64(seconds);
            while Instant::now() < deadline {
                if sys::foreground() != hwnd {
                    lost_focus = true; // never type into whatever took focus
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
        let released = sys::send_scan_key(vk, true);
        held?;
        released?;
        if lost_focus {
            return Err("Fortnite lost focus during the move; the key was released".to_string());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = shot(hwnd, "After", &conv_id).await?;
        Ok(json!({"ok": true, "key": name, "seconds": seconds, "input_sent": true, "movement_verified": false,
                  "before": before["path"], "after": after["path"], "files": [before, after]}))
    };
    run.await.map_err(failed)
}

// ------------------------------------------------------------------ Win32

/// ponytail: user32 bound here because `tools_window::win` (which has these calls) is a
/// private module outside this lane; swap to it once it is `pub` and has a scan-code key.
#[cfg(windows)]
#[allow(non_snake_case)]
mod sys {
    type Hwnd = isize;
    type EnumProc = unsafe extern "system" fn(Hwnd, isize) -> i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeyInput {
        vk: u16,
        scan: u16,
        flags: u32,
        time: u32,
        extra: usize,
    }

    /// INPUT's union is MOUSEINPUT-sized (32 bytes on 64-bit).
    #[repr(C)]
    #[derive(Clone, Copy)]
    union InputUnion {
        ki: KeyInput,
        _mouse: [u64; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Input {
        kind: u32,
        u: InputUnion,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<Input>() == 40);

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(each: EnumProc, param: isize) -> i32;
        fn IsWindowVisible(hwnd: Hwnd) -> i32;
        fn IsIconic(hwnd: Hwnd) -> i32;
        fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
        fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
        fn GetForegroundWindow() -> Hwnd;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
        fn MapVirtualKeyW(code: u32, map: u32) -> u32;
        fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
    }

    unsafe extern "system" fn collect(hwnd: Hwnd, found: isize) -> i32 {
        // SAFETY: `found` is the `&mut Vec` `clients` passed, alive for the enumeration.
        unsafe { (*(found as *mut Vec<Hwnd>)).push(hwnd) };
        1
    }

    fn title(hwnd: Hwnd) -> String {
        // SAFETY: a buffer of n + 1 u16s for a title of n.
        unsafe {
            let n = GetWindowTextLengthW(hwnd);
            if n <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; n as usize + 1];
            let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), n + 1).max(0) as usize;
            String::from_utf16_lossy(&buf[..got.min(n as usize)])
        }
    }

    /// Visible windows titled "Fortnite".
    pub fn clients() -> Result<Vec<(Hwnd, String)>, String> {
        let mut all: Vec<Hwnd> = Vec::new();
        // SAFETY: EnumWindows calls `collect` synchronously, before it returns.
        unsafe { EnumWindows(collect, &mut all as *mut Vec<Hwnd> as isize) };
        // SAFETY: a plain query.
        let shown = all.into_iter().filter(|h| unsafe { IsWindowVisible(*h) } != 0);
        Ok(shown.map(|h| (h, title(h))).filter(|(_, t)| t.trim().to_lowercase() == "fortnite").collect())
    }

    pub fn foreground() -> Hwnd {
        // SAFETY: a plain query.
        unsafe { GetForegroundWindow() }
    }

    pub fn set_foreground(hwnd: Hwnd) {
        // SAFETY: a plain call on a window handle.
        unsafe { SetForegroundWindow(hwnd) };
    }

    pub fn restore_if_minimized(hwnd: Hwnd) {
        // SAFETY: plain calls on a window handle.
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, 9); // SW_RESTORE
            }
        }
    }

    /// One key down or up by its scan code (games read scan codes, not virtual keys).
    pub fn send_scan_key(vk: u8, up: bool) -> Result<(), String> {
        const KEYEVENTF_SCANCODE: u32 = 8;
        const KEYEVENTF_KEYUP: u32 = 2;
        // SAFETY: a plain query.
        let scan = unsafe { MapVirtualKeyW(u32::from(vk), 0) } as u16;
        let flags = KEYEVENTF_SCANCODE | if up { KEYEVENTF_KEYUP } else { 0 };
        let input = Input { kind: 1, u: InputUnion { ki: KeyInput { vk: 0, scan, flags, time: 0, extra: 0 } } };
        // SAFETY: one live INPUT of the size passed.
        let sent = unsafe { SendInput(1, &input, std::mem::size_of::<Input>() as i32) };
        if sent == 1 { Ok(()) } else { Err("Windows rejected the keyboard input".into()) }
    }
}

#[cfg(not(windows))]
mod sys {
    pub fn clients() -> Result<Vec<(isize, String)>, String> {
        Err("Windows is required".into())
    }
    pub fn foreground() -> isize {
        0
    }
    pub fn set_foreground(_hwnd: isize) {}
    pub fn restore_if_minimized(_hwnd: isize) {}
    pub fn send_scan_key(_vk: u8, _up: bool) -> Result<(), String> {
        Err("Windows is required".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_stamps_are_utc_seconds() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(stamp_utc("[2026.10.02-13.05.09:123][  0]LogX: we are in playmode"), Some(1_790_946_309.0));
        assert_eq!(stamp_utc("LogX: we are in playmode"), None);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn play_mode_is_read_from_the_log() {
        let dir = std::env::temp_dir().join(format!("ducky-fn-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("FortniteGame.log");
        std::fs::write(&log, "[2026.10.02-13.05.00:000]Loading\n[2026.10.02-13.05.09:123]LogX: we are in playmode\n").unwrap();
        assert_eq!(gameplay_loaded_for_at(&log, 1_790_946_319.0), Some(10.0));
        std::fs::write(&log, "still loading\n").unwrap();
        assert_eq!(gameplay_loaded_for_at(&log, 0.0), None);
        std::fs::write(&log, "we are in playmode\n").unwrap();
        assert_eq!(gameplay_loaded_for_at(&log, 5.0), Some(0.0));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
