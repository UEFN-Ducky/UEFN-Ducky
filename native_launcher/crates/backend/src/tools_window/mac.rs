//! The window tools on macOS: UEFN does not run there, so its tools point at the PC
//! (`frontend.window_view.uefn_on_pc`); app popups have no reader (`MAC_REASON`); the
//! clipboard is `pbpaste`.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use serde_json::{json, Value};

use super::host::Host;

pub const MAC_REASON: &str = "App popups are read and pressed on Windows and Linux (X11) only. For UEFN, open your PC’s Ducky (Duckies → your PC) and run it there.";

/// `uefn_on_pc`. ponytail: always "your PC" with no `open_remote`; name the linked PC once
/// the device list has a Rust reader.
pub fn uefn_on_pc() -> Value {
    json!({"ok": false, "error": "UEFN runs on Windows. Open your PC’s Ducky (Duckies → your PC) and run it there.", "open_remote": []})
}

/// `dismiss_uefn_modal` on a Mac: `{**uefn_on_pc(), "clicked": False}`.
pub fn dismiss_save_modal() -> Value {
    let mut out = uefn_on_pc();
    out["clicked"] = json!(false);
    out
}

/// The clipboard's text through `pbpaste` (UTF-8 whatever the session's locale).
pub fn clipboard_text(h: &dyn Host) -> String {
    h.run(&["env", "LANG=en_US.UTF-8", "pbpaste"]).filter(|o| o.code == 0).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::host::Recorder;
    use super::*;

    #[test]
    fn uefn_tools_point_at_the_pc() {
        let out = dismiss_save_modal();
        assert_eq!(out["ok"], json!(false));
        assert_eq!(out["clicked"], json!(false));
        assert_eq!(out["open_remote"], json!([]));
        assert!(out["error"].as_str().is_some_and(|e| e.starts_with("UEFN runs on Windows.")));
    }

    #[test]
    fn clipboard_reads_pbpaste() {
        let h = Recorder::default().program("env").answer("env LANG=en_US.UTF-8 pbpaste", "copied");
        assert_eq!(clipboard_text(&h), "copied");
        assert_eq!(h.calls(), vec!["env LANG=en_US.UTF-8 pbpaste".to_string()]);
        assert_eq!(clipboard_text(&Recorder::default()), "");
    }
}
