//! The Chrome Web Store's own "Add to Chrome" adds the extension to the Browser, after Ducky's
//! question: the engine's installer never opens.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;

/// Give the store's page its button.
pub(super) unsafe fn watch(_id: &str, _gen: u64, _webview: &ICoreWebView2) -> windows::core::Result<()> {
    Ok(())
}

/// The page wants to go to `uri`: is that a word of the store's button to Ducky (`ducky-store:…`)
/// or a file only the engine's installer wants? True: the pane stays where it is. `pressed`: the
/// person started it.
pub(super) fn asked(_id: &str, _gen: u64, _uri: &str, _pressed: bool) -> bool {
    false
}
