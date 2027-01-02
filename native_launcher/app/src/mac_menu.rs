//! The Mac app's menu bar. macOS sends Command+C, V, X, A, Z and Q through it: without one a
//! web view can't even copy or paste from the keyboard.

use objc2::runtime::Sel;
use objc2::{sel, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
use objc2_foundation::NSString;

/// An entry: its title, what it asks of the view in front or of the app, and its key with
/// Command (a capital letter: with Shift too).
type Entry = (&'static str, Sel, &'static str);

fn menus() -> [(&'static str, Vec<Entry>); 3] {
    [
        ("UEFN Ducky", vec![("Hide UEFN Ducky", sel!(hide:), "h"), ("Quit UEFN Ducky", sel!(terminate:), "q")]),
        (
            "Edit",
            vec![
                ("Undo", sel!(undo:), "z"),
                ("Redo", sel!(redo:), "Z"),
                ("Cut", sel!(cut:), "x"),
                ("Copy", sel!(copy:), "c"),
                ("Paste", sel!(paste:), "v"),
                ("Select All", sel!(selectAll:), "a"),
            ],
        ),
        ("Window", vec![("Minimize", sel!(performMiniaturize:), "m")]),
    ]
}

/// Give the app its menu bar. On the main thread, once the event loop is made.
pub fn install() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let bar = NSMenu::new(mtm);
    for (title, entries) in menus() {
        let menu = NSMenu::new(mtm);
        menu.setTitle(&NSString::from_str(title));
        for (title, action, key) in entries {
            // SAFETY: every action takes one argument, the sender, as a menu item's must.
            let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), &NSString::from_str(title), Some(action), &NSString::from_str(key)) };
            menu.addItem(&item);
        }
        let slot = NSMenuItem::new(mtm);
        slot.setSubmenu(Some(&menu));
        bar.addItem(&slot);
    }
    NSApplication::sharedApplication(mtm).setMainMenu(Some(&bar));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_paste_and_quit_have_their_own_key() {
        let entries: Vec<Entry> = menus().into_iter().flat_map(|(_, entries)| entries).collect();
        for (action, key) in [(sel!(copy:), "c"), (sel!(paste:), "v"), (sel!(terminate:), "q")] {
            assert!(entries.iter().any(|entry| entry.1 == action && entry.2 == key), "{key}");
        }
        let mut keys: Vec<&str> = entries.iter().map(|entry| entry.2).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), entries.len(), "one key each");
    }
}
