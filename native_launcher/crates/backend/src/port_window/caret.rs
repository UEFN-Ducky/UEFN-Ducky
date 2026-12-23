//! Whether a window shows a text caret (`window_view.text_focus`): a phone watching it opens
//! its keyboard then.

use serde_json::Value;

use crate::store::pyjson::pystr;

/// `window_view._as_hwnd`: a decimal handle ("-5" too), else 0.
pub fn as_hwnd(view: &Value) -> i64 {
    let text = pystr(view);
    let text = text.trim();
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    text.parse().unwrap_or(0)
}

/// `window_view.text_focus`: the window's thread shows a text caret (the foreground
/// thread's for 0). Blocks briefly: run it in `spawn_blocking`.
///
/// ponytail: caret-only, as Python's. Apps that draw their own caret (Slate) report
/// nothing; the upgrade is UI Automation's focused element being an Edit.
#[cfg(windows)]
pub fn text_focus(hwnd: i64) -> bool {
    #[repr(C)]
    #[derive(Default)]
    struct Gui {
        cb_size: u32,
        flags: u32,
        active: isize,
        focus: isize,
        capture: isize,
        menu_owner: isize,
        move_size: isize,
        caret: isize,
        rc_caret: [i32; 4],
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        fn GetGUIThreadInfo(thread: u32, info: *mut Gui) -> i32;
    }
    const GUI_CARETBLINKING: u32 = 0x1;
    let mut info = Gui { cb_size: std::mem::size_of::<Gui>() as u32, ..Default::default() };
    let mut thread = 0;
    if hwnd > 0 {
        let mut pid = 0u32;
        // SAFETY: a plain handle and an out pointer to a local; a bad handle answers 0.
        thread = unsafe { GetWindowThreadProcessId(hwnd as isize, &mut pid) };
        if thread == 0 {
            return false;
        }
    }
    // SAFETY: `info` is a GUITHREADINFO with its size set, as the call requires.
    if unsafe { GetGUIThreadInfo(thread, &mut info) } == 0 {
        return false;
    }
    info.caret != 0 || info.flags & GUI_CARETBLINKING != 0
}

#[cfg(not(windows))]
pub fn text_focus(_hwnd: i64) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn handles_read_as_python_reads_them() {
        for (raw, want) in [(json!("123"), 123), (json!(" -5 "), -5), (json!(42), 42), (json!("abc"), 0), (json!(""), 0), (json!("-"), 0), (json!(1.5), 0), (Value::Null, 0)] {
            assert_eq!(as_hwnd(&raw), want, "{raw}");
        }
    }
}
