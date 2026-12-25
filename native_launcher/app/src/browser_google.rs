//! Which Google account is signed in, for the Browser's menu: its name, address and picture.
//! Nothing of it goes to agents or other plugins.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;

/// Read it off Google's own pages when the person opens one.
pub(super) unsafe fn watch(_id: &str, _gen: u64, _webview: &ICoreWebView2) -> windows::core::Result<()> {
    Ok(())
}

/// `browser_pane_logins("google")`: `{ok, signed_in, name, email, picture}`. None: answered later,
/// by `call_id`.
pub(super) fn call(_call_id: &str, _action: &str, _arg: &str) -> Option<Value> {
    Some(json!({"ok": false, "error": "not in this version"}))
}
