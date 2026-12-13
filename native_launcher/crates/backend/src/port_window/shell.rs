//! The desktop shell's side: the pywebview windows live in the Python process, which
//! serves `/__panel_api/<method>` on its own port (one below the listener's, as
//! `agent/turn/agents.rs` reaches it). A window call goes there as the page made it.
//! Plus the one OS check that needs no window object: a window's text caret.

use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::store::pyjson::pystr;

type Fields = Map<String, Value>;

/// A window call that does not come back in this long is a stuck shell, not a slow one.
const WAIT: Duration = Duration::from_secs(20);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

/// The shell's address (`panel_bind.panel_port` less one: `UEFN_DUCKY_PANEL_PORT`, else
/// the pair in `panel_port.json`, else 4200).
#[allow(clippy::disallowed_methods)] // one small file, read per window call
pub fn shell_base() -> String {
    let pinned = std::env::var("UEFN_DUCKY_PANEL_PORT").ok().and_then(|p| p.trim().parse::<i64>().ok()).filter(|p| *p != 0);
    let saved = || {
        let file: Value = std::fs::read(crate::app_data_dir().join("panel_port.json")).ok().and_then(|b| serde_json::from_slice(&b).ok())?;
        file["port"].as_i64().filter(|p| (1026..65535).contains(p))
    };
    format!("http://127.0.0.1:{}", pinned.or_else(saved).unwrap_or(4200) - 1)
}

/// `method` run by the shell with `args` (by name): its result, or its refusal.
pub async fn forward(method: &'static str, args: Fields) -> Result<Value, String> {
    let sent = crate::send_secret(CLIENT.post(format!("{}/__panel_api/{method}", shell_base())))
        .header("Content-Type", "application/json")
        .body(json!({"args": args}).to_string())
        .timeout(WAIT)
        .send()
        .await;
    let reply = match sent {
        Ok(resp) => match resp.bytes().await {
            Ok(body) => serde_json::from_slice::<Value>(&body).map_err(|e| e.to_string()),
            Err(err) => Err(err.to_string()),
        },
        Err(err) => Err(if err.is_connect() { "Ducky's window is not running".to_string() } else { err.to_string() }),
    };
    // ponytail: the shell quits inside `exit_all` and may never answer; Python answers True.
    if method == "exit_all" {
        return Ok(true.into());
    }
    let reply = reply?;
    if reply["ok"] == Value::Bool(true) {
        return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
    }
    Err(reply.get("error").map(pystr).unwrap_or_else(|| "method not allowed".into()))
}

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
    use super::*;

    #[test]
    fn handles_read_as_python_reads_them() {
        for (raw, want) in [(json!("123"), 123), (json!(" -5 "), -5), (json!(42), 42), (json!("abc"), 0), (json!(""), 0), (json!("-"), 0), (json!(1.5), 0), (Value::Null, 0)] {
            assert_eq!(as_hwnd(&raw), want, "{raw}");
        }
    }
}
