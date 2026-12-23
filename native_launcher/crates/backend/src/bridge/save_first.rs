//! Before a Verse build or push: save UEFN's unsaved packages, and press its "Save
//! Content" prompt while the request runs (`workflow/client.py::_presave_dirty_packages`,
//! `uefn_modal.save_modal_watchdog`). With packages unsaved UEFN answers `compileProject` /
//! `pushChanges` with that prompt, which holds its Slate thread: the request never returns.
//! An Epic call and a listener command that changes something are watched the same way.
//!
//! The watchdog presses only a UEFN window that showed up while a Ducky call was in
//! flight; one on screen when the call started is the person's and stays theirs. It posts
//! Enter to a Save window (Slate's default button is Save), clicks the Save or Yes button of
//! a Win32 one (a standard dialog's default may be No or Cancel), at most once per
//! [`AUTO_COOLDOWN_S`], and past [`LONE_AFTER`] the one button of a message box
//! (`tools_window::guard`). Python's last resort, a real keystroke, is left out: it lands in
//! whatever window has the person's focus.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::listener::listener;
use crate::tools_window::guard;

pub const AUTO_COOLDOWN_S: f64 = 4.0;
const POLL_S: f64 = 1.0;
/// A call that has waited this long gets a one-button message box pressed too.
const LONE_AFTER: Duration = Duration::from_secs(5);
const SKIP_FILE: &str = "uefn_verse_skip.json";
/// A standard Win32 dialog's window class.
const WIN32_DIALOG: &str = "#32770";

/// When the watchdog last pressed a prompt (shared by every call, as Python's is).
static LAST_PRESS: Mutex<Option<Instant>> = Mutex::new(None);
/// UEFN windows that appeared while a Ducky call was in flight (`_ducky_windows`).
static DUCKY_WINDOWS: LazyLock<Mutex<HashSet<isize>>> = LazyLock::new(Mutex::default);

/// `uefn_popups.verse_skip_active`: the UEFN that opened past its Verse errors still has
/// that level loaded, so saving it would break its devices.
pub async fn verse_skip_active() -> bool {
    let path = crate::app_data_dir().join(SKIP_FILE);
    let Ok(raw) = tokio::fs::read_to_string(&path).await else { return false };
    let Ok(data) = serde_json::from_str::<Value>(&raw) else { return false };
    let pids: HashSet<u32> = data["uefn_pids"].as_array().into_iter().flatten().filter_map(Value::as_u64).map(|p| p as u32).collect();
    if !pids.is_empty() {
        let live = tokio::task::spawn_blocking(|| uefn_windows().into_iter().map(|w| w.pid).collect::<HashSet<u32>>()).await.unwrap_or_default();
        if pids.is_disjoint(&live) {
            let _ = tokio::fs::remove_file(&path).await; // that UEFN is gone: a fresh one loads the level from disk
            return false;
        }
    }
    true
}

/// Run in UEFN: the open level closed without saving and loaded from disk, so its Verse
/// devices find their classes again.
const RELOAD_LEVEL: &str = r#"
world = unreal.get_editor_subsystem(unreal.UnrealEditorSubsystem).get_editor_world()
path = world.get_path_name().split(".")[0] if world else ""
result = {"level": path, "loaded": bool(path and level_sub.load_level(path))}
"#;

/// `uefn_popups.reload_level_after_clean_build`: Verse builds clean again, so a level that
/// was opened past its Verse errors is loaded from disk and saving works again. None when
/// nothing was skipped; `{loaded: false, error}` leaves saving off.
pub async fn reload_level_after_clean_build(chat: &str) -> Option<Value> {
    if !verse_skip_active().await {
        return None;
    }
    let failed = |why: &str| Some(json!({"loaded": false, "error": why.chars().take(300).collect::<String>()}));
    let out = match listener().send(chat, "execute_python", &json!({"code": RELOAD_LEVEL}), 120.0).await {
        Ok(out) => out,
        Err(error) => return failed(error.message()),
    };
    if out["result"]["loaded"] == true {
        let _ = tokio::fs::remove_file(crate::app_data_dir().join(SKIP_FILE)).await;
        return Some(out["result"].clone());
    }
    failed(out["stderr"].as_str().filter(|said| !said.trim().is_empty()).unwrap_or("load_level returned false"))
}

/// Save every dirty package through the listener when it answers its health check within
/// 0.5 s. Best-effort: offline or a failed save leaves the watchdog to press the prompt.
/// Some: what to say about a save that failed.
pub async fn presave_dirty_packages() -> Option<String> {
    if verse_skip_active().await {
        return None;
    }
    let client = listener();
    client.health(0.5).await?;
    let failed = client.send("", "save_all_dirty", &json!({"content": true, "maps": true}), 30.0).await.err()?;
    Some(format!("UEFN's open changes were not saved first ({}), so this ran on what UEFN had saved before.", failed.message()))
}

/// `workflow::request`'s wrapper: a `compileProject` or `pushChanges` saves first and is
/// watched for the Save prompt; every other command runs as it is. With the work's answer:
/// [`presave_dirty_packages`]' words when that save failed.
pub async fn around<F: Future>(command: &str, work: F) -> (F::Output, Option<String>) {
    if !matches!(command, "compileProject" | "pushChanges") {
        return (work.await, None);
    }
    let unsaved = presave_dirty_packages().await;
    (with_save_watchdog(work).await, unsaved)
}

/// Run `work`, pressing what UEFN puts up meanwhile: a Save prompt, then a message box with
/// one button.
pub async fn with_save_watchdog<F: Future>(work: F) -> F::Output {
    // The tests never reach for this PC's windows.
    if cfg!(test) || std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        return work.await;
    }
    let before: HashSet<isize> = tokio::task::spawn_blocking(|| uefn_windows().into_iter().map(|w| w.hwnd).collect()).await.unwrap_or_default();
    let persons: HashSet<isize> = {
        let ducky = DUCKY_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
        before.difference(&ducky).copied().collect()
    };
    let saves = !verse_skip_active().await;
    let watch = async {
        let begun = Instant::now();
        loop {
            let (persons, lone) = (persons.clone(), begun.elapsed() >= LONE_AFTER);
            let look = move || match saves.then(|| press_save_prompt(&persons)).flatten() {
                Some(title) => ("save", vec![json!({"title": title, "label": "Save"})]),
                None if lone => ("lone_ok", guard::press_lone_buttons(&persons.iter().map(|hwnd| *hwnd as i64).collect())),
                None => ("", Vec::new()),
            };
            let (kind, pressed) = tokio::task::spawn_blocking(look).await.unwrap_or_default();
            if let Some(api) = super::island_host::app() {
                for event in pressed {
                    crate::api::usage_events::popup(api, kind).await;
                    guard::log(api, event).await;
                }
            }
            tokio::time::sleep(Duration::from_secs_f64(POLL_S)).await;
        }
    };
    let out = tokio::select! {
        out = work => out,
        _ = watch => unreachable!("the watch never ends"),
    };
    // A popup this call opened but did not press stays Ducky's for the next call.
    let now: HashSet<isize> = tokio::task::spawn_blocking(|| uefn_windows().into_iter().map(|w| w.hwnd).collect()).await.unwrap_or_default();
    if !now.is_empty() {
        let mut ducky = DUCKY_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
        ducky.retain(|hwnd| now.contains(hwnd));
        ducky.extend(now.difference(&before).copied());
    }
    out
}

/// `uefn_modal.is_save_dialog_title`.
pub fn is_save_dialog_title(title: &str) -> bool {
    const HINTS: &[&str] = &[
        "save content", "save package", "save packages", "save level", "save map", "save all", "save changes",
        "unsaved", "checkout", "source control", "dirty package",
    ];
    const REJECT: &[&str] = &["delete", "discard", "uninstall", "quit", "exit", "export", "import", "rename", "as"];
    let t = title.trim().to_lowercase();
    if t.is_empty() || t.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| REJECT.contains(&word)) {
        return false;
    }
    HINTS.iter().any(|h| t.contains(h))
}

/// One visible top-level window of a UEFN process.
pub struct UefnWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub class: String,
    pub title: String,
}

/// Press the first UEFN Save window not in `skip`; its title when Enter was posted to one.
fn press_save_prompt(skip: &HashSet<isize>) -> Option<String> {
    let mut last = LAST_PRESS.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|at| at.elapsed().as_secs_f64() < AUTO_COOLDOWN_S) {
        return None;
    }
    let target = uefn_windows().into_iter().find(|w| !skip.contains(&w.hwnd) && is_save_window(&w.class, &w.title))?;
    let pressed = if target.class == WIN32_DIALOG { click_save_button(target.hwnd) } else { post_enter(target.hwnd) };
    pressed.then(|| {
        *last = Some(Instant::now());
        target.title
    })
}

/// A UEFN window the watchdog presses: a Save prompt, Slate's or a standard Win32 dialog.
fn is_save_window(class: &str, title: &str) -> bool {
    (class == "UnrealWindow" || class == WIN32_DIALOG) && is_save_dialog_title(title)
}

/// The button of a Win32 Save prompt that saves: "Save", "Save All", "Save Selected" or
/// "Yes", its `&` accelerator mark left out. Never Don't Save, No or Cancel.
#[cfg(any(windows, test))]
fn is_save_button(label: &str) -> bool {
    matches!(label.replace('&', "").trim().to_lowercase().as_str(), "save" | "save all" | "save selected" | "yes" | "yes to all")
}

// The user32 calls the watchdog needs, declared here so the crate needs no extra
// windows-sys feature (user32 is linked by every Windows GUI build already).
#[cfg(windows)]
#[allow(non_snake_case)]
mod user32 {
    use std::ffi::c_void;
    pub type Hwnd = *mut c_void;
    pub type EnumProc = unsafe extern "system" fn(Hwnd, isize) -> i32;
    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn EnumWindows(each: Option<EnumProc>, param: isize) -> i32;
        pub fn EnumChildWindows(parent: Hwnd, each: Option<EnumProc>, param: isize) -> i32;
        pub fn IsWindowVisible(hwnd: Hwnd) -> i32;
        pub fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        pub fn GetClassNameW(hwnd: Hwnd, buf: *mut u16, len: i32) -> i32;
        pub fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, len: i32) -> i32;
        pub fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
    }
}

#[cfg(windows)]
fn uefn_windows() -> Vec<UefnWindow> {
    use user32::*;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};

    fn image_is_uefn(pid: u32) -> bool {
        // SAFETY: a handle opened here is closed here; the buffer outlives the call.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut buf = [0u16; 1024];
            let mut size = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) != 0;
            CloseHandle(handle);
            ok && String::from_utf16_lossy(&buf[..size as usize]).replace('\\', "/").rsplit('/').next().unwrap_or_default().to_lowercase().starts_with("unrealeditorfortnite")
        }
    }

    unsafe extern "system" fn each(hwnd: Hwnd, found: isize) -> i32 {
        // SAFETY: `found` is the Vec passed to EnumWindows below, alive for the whole call.
        let found = unsafe { &mut *(found as *mut Vec<(isize, u32, String, String)>) };
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let mut class = [0u16; 256];
            let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
            let mut title = [0u16; 512];
            let t = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32).max(0) as usize;
            found.push((hwnd as isize, pid, String::from_utf16_lossy(&class[..n]), String::from_utf16_lossy(&title[..t])));
        }
        1
    }

    let mut all: Vec<(isize, u32, String, String)> = Vec::new();
    // SAFETY: the callback only touches `all`, which outlives EnumWindows.
    unsafe {
        EnumWindows(Some(each), &mut all as *mut _ as isize);
    }
    let mut uefn_pids: std::collections::HashMap<u32, bool> = std::collections::HashMap::new();
    all.into_iter()
        .filter(|(_, pid, _, _)| *uefn_pids.entry(*pid).or_insert_with(|| image_is_uefn(*pid)))
        .map(|(hwnd, pid, class, title)| UefnWindow { hwnd, pid, class, title })
        .collect()
}

#[cfg(windows)]
fn post_enter(hwnd: isize) -> bool {
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;
    const VK_RETURN: usize = 0x0D;
    const ENTER_SCANCODE: isize = 0x1C;
    // Slate reads the posted key from its own message pump: the dialog needs no focus, so a
    // stray Enter can never land in the person's window.
    let down = 1 | (ENTER_SCANCODE << 16);
    let up = down | (1 << 30) | (1 << 31);
    let hwnd = hwnd as user32::Hwnd;
    // SAFETY: posting to a window handle that may have closed is harmless (the call fails).
    unsafe { user32::PostMessageW(hwnd, WM_KEYDOWN, VK_RETURN, down) != 0 && user32::PostMessageW(hwnd, WM_KEYUP, VK_RETURN, up) != 0 }
}

// ponytail: UEFN under Wine/Proton (X11) is pressed by Python's XTest path; not here yet.
#[cfg(not(windows))]
fn uefn_windows() -> Vec<UefnWindow> {
    Vec::new()
}

/// Click the save button ([`is_save_button`]) of the Win32 dialog `hwnd`, if it has one.
#[cfg(windows)]
fn click_save_button(hwnd: isize) -> bool {
    use user32::*;
    const BM_CLICK: u32 = 0x00F5;

    unsafe extern "system" fn each(child: Hwnd, found: isize) -> i32 {
        // SAFETY: `found` is the Vec passed to EnumChildWindows below, alive for the whole call.
        let found = unsafe { &mut *(found as *mut Vec<(isize, String, String)>) };
        unsafe {
            let mut class = [0u16; 64];
            let n = GetClassNameW(child, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
            let mut text = [0u16; 128];
            let t = GetWindowTextW(child, text.as_mut_ptr(), text.len() as i32).max(0) as usize;
            found.push((child as isize, String::from_utf16_lossy(&class[..n]), String::from_utf16_lossy(&text[..t])));
        }
        1
    }

    let mut children: Vec<(isize, String, String)> = Vec::new();
    // SAFETY: the callback only touches `children`, which outlives EnumChildWindows.
    unsafe {
        EnumChildWindows(hwnd as Hwnd, Some(each), &mut children as *mut _ as isize);
    }
    let Some((button, _, _)) = children.into_iter().find(|(_, class, text)| class.eq_ignore_ascii_case("Button") && is_save_button(text)) else { return false };
    // Posted, as Enter is: the dialog's own message pump presses it, no focus needed.
    // SAFETY: posting to a window handle that may have closed is harmless (the call fails).
    unsafe { PostMessageW(button as Hwnd, BM_CLICK, 0, 0) != 0 }
}

#[cfg(not(windows))]
fn post_enter(_hwnd: isize) -> bool {
    false
}

#[cfg(not(windows))]
fn click_save_button(_hwnd: isize) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_titles_follow_python() {
        assert!(is_save_dialog_title("Save Content"));
        assert!(is_save_dialog_title("Unsaved changes"));
        assert!(!is_save_dialog_title("Save Level As"));
        assert!(!is_save_dialog_title("Delete unsaved assets"));
        assert!(!is_save_dialog_title("Fortnite"));
    }

    #[test]
    fn a_win32_save_prompt_is_pressed_on_its_save_or_yes_button_and_never_on_no() {
        assert!(is_save_window("UnrealWindow", "Save Content"));
        assert!(is_save_window("#32770", "Save Changes"), "a standard Win32 dialog too");
        assert!(!is_save_window("#32770", "Delete unsaved assets"));
        assert!(!is_save_window("Notepad", "Save Content"), "only the two dialog kinds");
        for label in ["&Save", "Save All", "Save &Selected", "&Yes", " yes ", "Yes to &All"] {
            assert!(is_save_button(label), "{label}");
        }
        for label in ["Do&n't Save", "&No", "Cancel", "Save As...", ""] {
            assert!(!is_save_button(label), "{label}");
        }
    }
}
