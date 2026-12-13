//! `list_window_views` (`window_view.list_window_views`): the screens and the other apps'
//! windows a phone can watch and drive. Answered here, not by the desktop shell: the native
//! app has no Python shell, and a forwarded call left the phone with an empty list.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::api::Api;

const JUNK_TITLES: &[&str] = &["Program Manager", "DWM Notification Window", "Windows Input Experience"];
const MIN_VIEW: i32 = 100;

/// `window_view.kind_for`.
pub fn kind_for(title: &str, exe: &str) -> &'static str {
    let blob = format!("{title} {exe}").to_lowercase();
    if blob.contains("unrealeditorfortnite") || blob.contains("unreal editor for fortnite") {
        "uefn"
    } else if blob.contains("blender") {
        "blender"
    } else {
        "app"
    }
}

/// `window_view._keep_window`: Alt-Tab-ish, titled, unowned, not a tool/cloaked/tiny window.
pub fn keep_window(title: &str, owned: bool, toolwindow: bool, cloaked: bool, iconic: bool, width: i32, height: i32) -> bool {
    if title.is_empty() || JUNK_TITLES.contains(&title) || owned || toolwindow || cloaked {
        return false;
    }
    iconic || (width >= MIN_VIEW && height >= MIN_VIEW)
}

/// "Entire desktop", plus one row per display when there are two or more.
pub fn screen_rows(monitors: &[[i32; 4]]) -> Vec<Value> {
    let mut rows = vec![json!({"id": "desktop", "title": "Entire desktop", "kind": "desktop"})];
    if monitors.len() >= 2 {
        for (i, [_, _, w, h]) in monitors.iter().enumerate() {
            rows.push(json!({"id": format!("monitor:{i}"), "title": format!("Display {} ({w}\u{d7}{h})", i + 1), "kind": "monitor"}));
        }
    }
    rows
}

/// Screens, then UEFN, Blender and the rest; by title within a kind.
pub fn sorted(mut rows: Vec<Value>) -> Vec<Value> {
    let rank = |kind: &str| match kind {
        "desktop" => 0,
        "monitor" => 1,
        "uefn" => 2,
        "blender" => 3,
        _ => 4,
    };
    rows.sort_by_cached_key(|r| (rank(r["kind"].as_str().unwrap_or("app")), r["title"].as_str().unwrap_or("").to_lowercase()));
    rows
}

pub async fn list_window_views(_api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    Ok(tokio::task::spawn_blocking(os::rows).await.unwrap_or_default().into())
}

#[cfg(not(windows))]
mod os {
    pub fn rows() -> Vec<serde_json::Value> {
        Vec::new()
    }
}

#[cfg(windows)]
mod os {
    #![allow(non_snake_case)]
    use std::ffi::c_void;

    use serde_json::{json, Value};

    use super::{keep_window, kind_for, screen_rows, sorted};
    use crate::tools_window::win;

    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct MonitorInfo {
        size: u32,
        monitor: Rect,
        work: Rect,
        flags: u32,
    }

    type MonitorProc = unsafe extern "system" fn(isize, isize, *mut Rect, isize) -> i32;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumDisplayMonitors(hdc: isize, clip: *const Rect, each: MonitorProc, param: isize) -> i32;
        fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(hwnd: isize, attr: u32, out: *mut c_void, size: u32) -> i32;
    }

    unsafe extern "system" fn monitor_row(monitor: isize, _hdc: isize, _clip: *mut Rect, param: isize) -> i32 {
        // SAFETY: `param` is the Vec `monitors` lends for the length of EnumDisplayMonitors.
        let found = unsafe { &mut *(param as *mut Vec<(u8, [i32; 4])>) };
        let mut info = MonitorInfo { size: std::mem::size_of::<MonitorInfo>() as u32, ..Default::default() };
        // SAFETY: `info` is sized and outlives the call.
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            let r = &info.monitor;
            found.push((u8::from(info.flags & 1 == 0), [r.left, r.top, r.right - r.left, r.bottom - r.top]));
        }
        1
    }

    /// (left, top, width, height) per display, the primary first, then left to right: the
    /// order `monitor:N` means to the launcher's capture.
    fn monitors() -> Vec<[i32; 4]> {
        let mut found: Vec<(u8, [i32; 4])> = Vec::new();
        // SAFETY: the callback only touches `found`, which outlives the call.
        unsafe { EnumDisplayMonitors(0, std::ptr::null(), monitor_row, &mut found as *mut _ as isize) };
        found.sort_by_key(|(primary, m)| (*primary, m[0], m[1]));
        found.into_iter().map(|(_, m)| m).collect()
    }

    fn cloaked(hwnd: isize) -> bool {
        let mut value = 0u32;
        // SAFETY: DWMWA_CLOAKED (14) into a u32 that outlives the call.
        let hr = unsafe { DwmGetWindowAttribute(hwnd, 14, &mut value as *mut u32 as *mut c_void, 4) };
        hr == 0 && value != 0
    }

    fn window_rows() -> Vec<Value> {
        let mine = win::our_pids();
        win::top_windows()
            .into_iter()
            .filter_map(|hwnd| {
                let iconic = win::iconic(hwnd);
                if !win::is_window(hwnd) || (!win::visible(hwnd) && !iconic) {
                    return None;
                }
                let pid = win::pid(hwnd);
                if mine.contains(&pid) {
                    return None;
                }
                let title = win::text(hwnd).trim().to_string();
                let [l, t, r, b] = win::raw_rect(hwnd);
                let tool = win::ex_style(hwnd) & 0x80 != 0; // WS_EX_TOOLWINDOW
                if !keep_window(&title, win::owner(hwnd) != 0, tool, cloaked(hwnd), iconic, r - l, b - t) {
                    return None;
                }
                let kind = kind_for(&title, &win::exe_name(pid));
                Some(json!({"id": hwnd.to_string(), "title": title.chars().take(80).collect::<String>(), "kind": kind}))
            })
            .collect()
    }

    pub fn rows() -> Vec<Value> {
        let mut rows = screen_rows(&monitors());
        rows.extend(window_rows());
        sorted(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_displays_list_each_one_after_the_desktop() {
        let rows = screen_rows(&[[0, 0, 2560, 1440], [-1920, 0, 1920, 1080]]);
        let ids: Vec<_> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["desktop", "monitor:0", "monitor:1"]);
        assert_eq!(rows[2]["title"], "Display 2 (1920\u{d7}1080)");
        assert_eq!(screen_rows(&[[0, 0, 1920, 1080]]).len(), 1, "one display: the desktop only");
    }

    #[test]
    fn windows_are_kept_and_kinded_as_python_does() {
        assert!(keep_window("Notepad", false, false, false, false, 800, 600));
        assert!(keep_window("Minimized", false, false, false, true, 0, 0));
        assert!(!keep_window("", false, false, false, false, 800, 600));
        assert!(!keep_window("Program Manager", false, false, false, false, 800, 600));
        assert!(!keep_window("Owned", true, false, false, false, 800, 600));
        assert!(!keep_window("Tool", false, true, false, false, 800, 600));
        assert!(!keep_window("Cloaked", false, false, true, false, 800, 600));
        assert!(!keep_window("Tiny", false, false, false, false, 99, 600));
        assert_eq!(kind_for("Smashfort - Unreal Editor for Fortnite", ""), "uefn");
        assert_eq!(kind_for("x", "C:/b/UnrealEditorFortnite-Win64-Shipping.exe"), "uefn");
        assert_eq!(kind_for("scene.blend", "blender.exe"), "blender");
        assert_eq!(kind_for("Chrome", "chrome.exe"), "app");
    }

    #[test]
    fn screens_sort_first_then_uefn_blender_apps() {
        let row = |title: &str, kind: &str| json!({"id": title, "title": title, "kind": kind});
        let got = sorted(vec![row("b app", "app"), row("Blender", "blender"), row("A app", "app"), row("Display 1", "monitor"), row("UEFN", "uefn"), row("Entire desktop", "desktop")]);
        let titles: Vec<_> = got.iter().map(|r| r["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["Entire desktop", "Display 1", "UEFN", "Blender", "A app", "b app"]);
    }
}
