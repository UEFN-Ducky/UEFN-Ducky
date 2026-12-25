//! Files a page saves: how far each one is, for the Browser's own list, and what the person does
//! with it there.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;

/// Follow this page's downloads.
pub(super) unsafe fn watch(_id: &str, _gen: u64, _webview: &ICoreWebView2) -> windows::core::Result<()> {
    Ok(())
}

/// `browser_pane_command(pid, "download", {id, do})`. None: answered later, by `call_id`.
pub(super) fn command(_call_id: &str, _pid: &str, _arg: Option<&Value>) -> Option<Value> {
    Some(json!({"ok": false, "error": "no such download"}))
}
