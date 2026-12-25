//! A page moves to another of Ducky's windows with its tab: the same control, nothing loads again.
//!
//! A child of `browser_pane.rs`, which holds the panes.

/// The window `wid` is about to go. Its pages wait, hidden, under the main window for the window
/// their tab opens in next.
pub(super) fn window_closing(_wid: &str) {}
