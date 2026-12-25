//! What a page itself says and asks, in Ducky's dialogs instead of Edge's: alert, confirm, prompt
//! and leaving with changes, a site's sign-in box, starting another program, and the right-click
//! menu.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;

/// Take the engine's own boxes over on this page.
pub(super) unsafe fn watch(_id: &str, _gen: u64, _webview: &ICoreWebView2) -> windows::core::Result<()> {
    Ok(())
}
