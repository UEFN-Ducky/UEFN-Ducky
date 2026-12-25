//! Ducky's own question over a page of the Browser: a small page of its own (`ask.html`) that no
//! plugin's script can reach. [`show`] is the one door to it; [`super::guard::ask`] is the short
//! way for a yes or a no.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use serde_json::Value;

/// One question.
pub(super) struct Ask {
    /// Which dialog (`src/ask/kinds.tsx`): "confirm", "extension_add", "permission"...
    pub(super) kind: &'static str,
    /// The pane that asks. The dialog lies over it, and the answer is no once that pane closes,
    /// moves away or goes on to another page. "": a question of Ducky's own, over the main window.
    pub(super) pane: String,
    /// What the dialog shows, by the names the page reads.
    pub(super) fields: Value,
    /// The question in words, for the Windows box when the dialog can't come up.
    pub(super) plain: String,
}

/// What the person pressed.
pub(super) struct Reply {
    pub(super) yes: bool,
    /// What they filled in: `text`, `remember`, `name`, `password`, `pick`.
    pub(super) fields: Value,
}

/// Ask, and run `then` with the answer, later: check again there what the question was about. In
/// tests the answer is there at once (`live::person_says`).
pub(super) fn show(question: Ask, then: impl FnOnce(Reply) + 'static) {
    let yes = in_a_box(&question.plain);
    then(Reply { yes, fields: Value::Null });
}

/// The Windows box: No unless they press Yes, and no script can press a button in it.
pub(super) fn in_a_box(question: &str) -> bool {
    #[cfg(test)]
    return super::live::person_says(question);
    #[cfg(not(test))]
    {
        use windows::core::{w, HSTRING};
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO};
        let owner = super::super::window_of("main").map(|(hwnd, _)| hwnd);
        unsafe { MessageBoxW(owner, &HSTRING::from(question), w!("UEFN Ducky"), MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING) == IDYES }
    }
}
