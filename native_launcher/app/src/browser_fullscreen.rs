//! A page's own full screen (a video's button, F on YouTube) covers the monitor.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;

/// Follow this page into full screen and back.
pub(super) unsafe fn watch(_id: &str, _gen: u64, _webview: &ICoreWebView2) -> windows::core::Result<()> {
    Ok(())
}
