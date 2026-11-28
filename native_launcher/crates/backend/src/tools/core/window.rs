//! `uefn_window_list` and `uefn_wait_window` (`uefn_windows.py`, `uefn_modal._enum_uefn_windows`):
//! the UEFN process's visible top-level windows, by native title.
//!
//! ponytail: user32 is bound here by hand (`extern "system"`): the crate's `windows-sys`
//! lacks `Win32_UI_WindowsAndMessaging`, and Cargo.toml is not this lane's. Swap to
//! windows-sys once that feature is on. Capture, click, key, the popups and the modal
//! stay Python's (they need GDI capture, input injection and the chat's capture folder),
//! as does every window tool off Windows (X11 / macOS paths): `tools::run` passes them through.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{arg_bool, arg_str, text, tool_json};

const WAIT_CAP_S: f64 = 300.0;

pub fn runs_here(name: &str) -> bool {
    !matches!(name, "uefn_window_list" | "uefn_wait_window") || cfg!(windows)
}

/// One UEFN window: `(hwnd, title, owned, rect)`; rect None when hidden or minimized.
type Window = (isize, String, bool, Option<[i32; 4]>);

#[cfg(windows)]
mod win {
    use super::Window;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};

    type Hwnd = isize;
    const GW_OWNER: u32 = 4;
    const UEFN_EXES: [&str; 3] = ["unrealeditorfortnite.exe", "unrealeditorfortnite-win64-shipping.exe", "unrealeditorfortnite-win64-debuggame.exe"];

    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(callback: unsafe extern "system" fn(Hwnd, isize) -> i32, lparam: isize) -> i32;
        fn IsWindow(hwnd: Hwnd) -> i32;
        fn IsWindowVisible(hwnd: Hwnd) -> i32;
        fn IsIconic(hwnd: Hwnd) -> i32;
        fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
        fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
        fn GetWindow(hwnd: Hwnd, cmd: u32) -> Hwnd;
    }

    unsafe extern "system" fn collect(hwnd: Hwnd, found: isize) -> i32 {
        // SAFETY: `found` is the `&mut Vec` `top_windows` passed, alive for the whole call.
        unsafe { (*(found as *mut Vec<Hwnd>)).push(hwnd) };
        1
    }

    fn top_windows() -> Vec<Hwnd> {
        let mut found: Vec<Hwnd> = Vec::new();
        // SAFETY: EnumWindows calls `collect` synchronously, before it returns.
        unsafe { EnumWindows(collect, &mut found as *mut Vec<Hwnd> as isize) };
        found
    }

    /// `_pid_is_uefn`, each answer kept 60 s (`_PID_CACHE_TTL_SEC`).
    /// ponytail: the cache never drops old pids; a few bytes per process seen.
    fn pid_is_uefn(pid: u32) -> bool {
        use std::collections::HashMap;
        use std::sync::{LazyLock, Mutex};
        use std::time::{Duration, Instant};
        static CACHE: LazyLock<Mutex<HashMap<u32, (bool, Instant)>>> = LazyLock::new(Default::default);
        if let Some((hit, at)) = CACHE.lock().ok().and_then(|cache| cache.get(&pid).copied()) {
            if at.elapsed() < Duration::from_secs(60) {
                return hit;
            }
        }
        let found = look_up_pid(pid);
        if let Ok(mut cache) = CACHE.lock() {
            cache.insert(pid, (found, Instant::now()));
        }
        found
    }

    fn look_up_pid(pid: u32) -> bool {
        let mut buf = vec![0u16; 32768];
        let mut size = buf.len() as u32;
        // SAFETY: a handle we close, and a buffer of `size` u16s.
        let image = unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) != 0;
            CloseHandle(handle);
            if ok { String::from_utf16_lossy(&buf[..size as usize]) } else { String::new() }
        };
        let name = image.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_lowercase();
        UEFN_EXES.contains(&name.as_str()) || name.starts_with("unrealeditorfortnite")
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

    /// `window_view._window_box`.
    fn rect(hwnd: Hwnd) -> Option<[i32; 4]> {
        let mut r = Rect::default();
        // SAFETY: plain calls on a window handle, `r` outlives them.
        unsafe {
            if IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 || GetWindowRect(hwnd, &mut r) == 0 {
                return None;
            }
        }
        Some([r.left, r.top, r.right, r.bottom])
    }

    pub fn uefn_windows() -> Vec<Window> {
        let mut out = Vec::new();
        for hwnd in top_windows() {
            let mut pid = 0u32;
            // SAFETY: plain calls on a window handle.
            let (visible, owned) = unsafe {
                if IsWindowVisible(hwnd) == 0 {
                    continue;
                }
                GetWindowThreadProcessId(hwnd, &mut pid);
                (true, GetWindow(hwnd, GW_OWNER) != 0)
            };
            if visible && pid != 0 && pid_is_uefn(pid) {
                out.push((hwnd, title(hwnd), owned, rect(hwnd)));
            }
        }
        out
    }
}

#[cfg(not(windows))]
mod win {
    pub fn uefn_windows() -> Vec<super::Window> {
        Vec::new()
    }
}

fn row((hwnd, title, owned, rect): &Window) -> Value {
    let rect = match rect {
        Some([l, t, r, b]) => json!({"left": l, "top": t, "right": r, "bottom": b, "width": r - l, "height": b - t}),
        None => json!({}),
    };
    json!({"hwnd": hwnd, "title": title, "rect": rect, "owned": owned})
}

/// `list_uefn_windows`.
pub fn list_windows(title_regex: &str, windows: &[Window]) -> Value {
    let pattern = if title_regex.trim().is_empty() {
        None
    } else {
        match regex::RegexBuilder::new(title_regex).case_insensitive(true).build() {
            Ok(pattern) => Some(pattern),
            Err(err) => return json!({"ok": false, "error": format!("bad title regex: {err}"), "windows": []}),
        }
    };
    let rows: Vec<Value> = windows.iter().filter(|w| pattern.as_ref().is_none_or(|p| p.is_match(&w.1))).map(row).collect();
    json!({"ok": true, "windows": rows})
}

async fn listed(title_regex: String) -> Value {
    tokio::task::spawn_blocking(move || list_windows(&title_regex, &win::uefn_windows()))
        .await
        .unwrap_or_else(|stopped| json!({"ok": false, "error": stopped.to_string(), "windows": []}))
}

pub async fn uefn_window_list(args: Value, _identity: Value) -> Value {
    text(tool_json(&listed(arg_str(&args, "title_regex")).await, arg_bool(&args, "pretty")))
}

/// `wait_uefn_window`: the first match, polled every half second up to the capped timeout.
pub async fn uefn_wait_window(args: Value, _identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let pattern = arg_str(&args, "title_regex").trim().to_string();
    if pattern.is_empty() {
        return text(tool_json(&json!({"ok": false, "error": "title_regex required"}), pretty));
    }
    let timeout = match args.get("timeout") {
        None => 120.0,
        Some(v) => v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0.0),
    };
    let deadline = Instant::now() + Duration::from_secs_f64(timeout.clamp(1.0, WAIT_CAP_S));
    while Instant::now() < deadline {
        let last = listed(pattern.clone()).await;
        if last["ok"] == false {
            return text(tool_json(&last, pretty));
        }
        if let Some(Value::Object(hit)) = last["windows"].get(0) {
            let mut out = serde_json::Map::from_iter([("ok".to_string(), json!(true))]);
            out.extend(hit.clone());
            return text(tool_json(&Value::Object(out), pretty));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    text(tool_json(&json!({"ok": false, "error": "timed out waiting for window", "title_regex": pattern}), pretty))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_filters_by_title_without_case() {
        let windows: Vec<Window> = vec![(7, "Unreal Editor".into(), false, Some([0, 0, 100, 50])), (9, "Save Content".into(), true, None)];
        let out = list_windows("save", &windows);
        assert_eq!(out, json!({"ok": true, "windows": [{"hwnd": 9, "title": "Save Content", "rect": {}, "owned": true}]}));
        assert_eq!(list_windows(" ", &windows)["windows"][0]["rect"], json!({"left": 0, "top": 0, "right": 100, "bottom": 50, "width": 100, "height": 50}));
        assert_eq!(list_windows("(", &windows)["ok"], false);
    }
}
